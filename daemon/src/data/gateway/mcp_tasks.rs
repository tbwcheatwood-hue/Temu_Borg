//! Async MCP task API plus the tool-catalog cache refresh hook.
//!
//! A task is created here, executed on a daemon-owned future, and observed
//! through the registry. Cancellation stops the task and the tool runner bounds
//! the child process with its own process-group timeout, so a cancelled call
//! never leaves a worker command running past `async_task_timeout_secs`.

use super::{GatewayState, api_error};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Debug, Deserialize)]
pub struct CreateTaskRequest {
    pub tool: String,
    #[serde(default)]
    pub args: Value,
    #[serde(default)]
    pub node_id: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Server-issued single-use grant for a `mutating` / `restricted` tool.
    #[serde(default)]
    pub approval_id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct InvalidateRequest {
    #[serde(default)]
    pub scope: Option<String>,
}

pub async fn list_tasks(State(state): State<GatewayState>) -> Response {
    state.mcp_tasks.sweep_timeouts();
    axum::Json(json!({ "tasks": state.mcp_tasks.list() })).into_response()
}

pub async fn get_task(State(state): State<GatewayState>, Path(task_id): Path<String>) -> Response {
    state.mcp_tasks.sweep_timeouts();
    match state.mcp_tasks.get(&task_id) {
        Some(task) => axum::Json(task).into_response(),
        None => api_error(StatusCode::NOT_FOUND, format!("no task {task_id}")),
    }
}

pub async fn create_task(
    State(state): State<GatewayState>,
    axum::Json(body): axum::Json<CreateTaskRequest>,
) -> Response {
    let tool = body.tool.trim().to_string();
    if tool.is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "missing field `tool`");
    }
    state.mcp_tasks.sweep_timeouts();
    let node_id = body
        .node_id
        .clone()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| state.swarm.identity().to_hex());
    let task_id = state.mcp_tasks.create(&tool, &node_id);
    let snapshot = state.mcp_tasks.get(&task_id).unwrap_or_default();

    let bg = state.clone();
    let id = task_id.clone();
    let args = body.args.clone();
    let timeout_ms = body.timeout_ms;
    let approval_id = body
        .approval_id
        .clone()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty());
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        bg.mcp_tasks.mark_running(&id);
        if bg.mcp_tasks.cancel_requested(&id) {
            return;
        }
        let budget = timeout_ms
            .map(Duration::from_millis)
            .unwrap_or_else(|| bg.mcp_tasks.timeout());
        // The task id owns every command group started below, so a DELETE can
        // kill the whole tree immediately instead of waiting for the timeout.
        let res = crate::tools::sandbox::TASK_OWNER
            .scope(id.clone(), async {
                bg.mcp_router
                    .dispatch(
                        &tool,
                        args,
                        None,
                        None,
                        approval_id,
                        Some(budget.as_millis() as u64),
                    )
                    .await
            })
            .await;
        if bg.mcp_tasks.cancel_requested(&id) {
            return;
        }
        if res.ok {
            if !res.output.is_empty() {
                bg.mcp_tasks.append_stdout(&id, &res.output);
            }
            bg.mcp_tasks.finish(&id, res.exit_code);
        } else {
            if !res.output.is_empty() {
                bg.mcp_tasks.append_stderr(&id, &res.output);
            }
            bg.mcp_tasks.fail(&id, &res.status);
        }
        crate::trace::record_async(
            std::sync::Arc::clone(&bg.traces),
            crate::trace::TraceContext::new_root(),
            crate::trace::SPAN_MCP_EXEC,
            started,
            res.ok,
            serde_json::json!({
                "task_id": id,
                "tool": res.tool,
                "status": res.status,
                "exit_code": res.exit_code,
                "async_task": true,
            }),
            Some(res.node_id.clone()),
        );
    });

    (StatusCode::ACCEPTED, axum::Json(json!({ "task": snapshot }))).into_response()
}

pub async fn cancel_task(
    State(state): State<GatewayState>,
    Path(task_id): Path<String>,
) -> Response {
    // Kill first: a cancelled task must not be able to finish between the
    // cancel flag and the teardown.
    let killed = crate::tools::sandbox::kill_task_groups(&task_id);
    match state.mcp_tasks.cancel(&task_id) {
        Some(task) => axum::Json(json!({
            "cancelled": true,
            "killed_process_groups": killed,
            "task": task,
        }))
        .into_response(),
        None => api_error(StatusCode::NOT_FOUND, format!("no task {task_id}")),
    }
}

pub async fn invalidate_catalog(
    State(state): State<GatewayState>,
    body: Option<axum::Json<InvalidateRequest>>,
) -> Response {
    let scope = body
        .and_then(|axum::Json(body)| body.scope)
        .map(|scope| scope.trim().to_string())
        .filter(|scope| !scope.is_empty());
    let invalidated = state.catalog.invalidate(scope.as_deref());
    axum::Json(json!({ "invalidated": invalidated })).into_response()
}

/// SSE view of one task: the current snapshot, then every later change until
/// the task reaches a terminal state.
pub async fn task_stream(
    State(state): State<GatewayState>,
    Path(task_id): Path<String>,
) -> Response {
    let Some(snapshot) = state.mcp_tasks.get(&task_id) else {
        return api_error(StatusCode::NOT_FOUND, format!("no task {task_id}"));
    };
    let mut rx = state.mcp_tasks.subscribe();
    let (tx, mpsc_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);

    tokio::spawn(async move {
        if send_event(&tx, json!({ "task": snapshot.clone() })).await.is_err() {
            return;
        }
        if snapshot.is_terminal() {
            let _ = send_event(&tx, json!({ "done": true })).await;
            return;
        }
        loop {
            match rx.recv().await {
                Ok(task) if task.task_id == task_id => {
                    let terminal = task.is_terminal();
                    if send_event(&tx, json!({ "task": task })).await.is_err() {
                        return;
                    }
                    if terminal {
                        let _ = send_event(&tx, json!({ "done": true })).await;
                        return;
                    }
                }
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    });

    let stream = futures_util::stream::unfold(mpsc_rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(axum::body::Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn send_event(
    tx: &mpsc::Sender<Result<Bytes, std::io::Error>>,
    value: Value,
) -> Result<(), ()> {
    let chunk = format!("data: {value}\n\n");
    tx.send(Ok(Bytes::from(chunk))).await.map_err(|_| ())
}
