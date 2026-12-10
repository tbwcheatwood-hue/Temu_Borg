//! Gateway routes for orchestration. Child of `gateway` so it can load models through the existing broker.

use super::{ensure_loaded, openai_error, GatewayState};
use crate::config::OrchestratorMode;
use crate::orchestrator::{Completer, CompleteRequest, CompleteResponse, ModelCand, TaskRequest, ToolEvidence};
use crate::registry::LoadState;
use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use std::sync::atomic::Ordering;

pub fn catalog(state: &GatewayState) -> Vec<ModelCand> {
    let registry = state.swarm.registry();
    let reg = registry.read().unwrap();
    reg.all()
        .into_iter()
        .map(|model| {
            let node = model.host_node.and_then(|id| state.swarm.node_info(&id));
            let active_metrics = node.as_ref().and_then(|n| n.active_link_metrics());
            let is_local = model.host_node == Some(state.swarm.identity());
            let (link_quality_score, latency_ms, network_degraded) = if is_local {
                (Some(1.0), Some(0.0), false)
            } else if let Some(m) = active_metrics.filter(|m| m.sample_count > 0) {
                let degraded = m.quality_tier == crate::link::LinkQualityTier::Poor
                    || m.packet_loss_ratio > 0.05;
                (Some(m.quality_score), m.rtt_ms, degraded)
            } else {
                (None, None, false)
            };
            ModelCand {
                id: model.id.clone(),
                roles: model.roles.clone(),
                loaded: model.load_state == LoadState::Loaded,
                node_id: model.host_node.map(|id| id.to_hex()).unwrap_or_default(),
                gpu: model.gpu_allocation.as_deref().and_then(|value| value.parse().ok()),
                memory: model.memory_requirement_bytes,
                quant: model.quantization.to_string(),
                tokens_per_sec: model.historical_tokens_per_sec,
                healthy: model.host_node.is_some_and(|id| state.swarm.execution_ready(&id))
                    && model.load_state != LoadState::LoadFailed
                    && model.backend_compatible,
                link_quality_score,
                latency_ms,
                network_degraded,
            }
        })
        .collect()
}

#[allow(clippy::result_large_err)]
pub async fn maybe_chat(state: &GatewayState, body: &mut serde_json::Value) -> Result<Option<Response>, Response> {
    if !crate::data::orchestrate::wants_orchestration(body) || !state.orchestrator.enabled() {
        crate::data::orchestrate::strip_meta(body);
        return Ok(None);
    }
    let mode = crate::data::orchestrate::requested_mode(body, state.swarm.config().orchestrator.mode);
    let prompt = crate::data::orchestrate::user_text(body);
    let class = crate::orchestrator::plan::classify(&prompt);
    let forced = body.get("model").and_then(|model| model.as_str()) == Some("swarm/orchestrate");
    if mode == OrchestratorMode::Direct || (!forced && crate::orchestrator::plan::prefers_direct(mode, &class)) {
        crate::data::orchestrate::strip_meta(body);
        if body.get("model").and_then(|model| model.as_str()) == Some("swarm/auto") {
            return Err(openai_error(StatusCode::BAD_REQUEST, "swarm/auto needs a real model for a direct reply").into_response());
        }
        return Ok(None);
    }
    let preferred = body.get("model").and_then(|model| model.as_str()).filter(|model| !model.starts_with("swarm/")).map(str::to_string);
    let max_tokens = body.get("max_tokens").and_then(|value| value.as_u64()).unwrap_or(512).min(4096) as u32;
    let stream = body.get("stream").and_then(|value| value.as_bool()).unwrap_or(false);
    let request_id = body.get("temu_borg").and_then(|meta| meta.get("request_id")).and_then(|value| value.as_str()).map(str::to_string);
    let workflow = state
        .orchestrator
        .run(
            TaskRequest { id: request_id, prompt, mode, preferred_model: preferred, max_tokens, tools: tools_requested(body) },
            &catalog(state),
            &GatewayCompleter { state: state.clone() },
        )
        .await
        .map_err(|error| openai_error(StatusCode::BAD_GATEWAY, error).into_response())?;
    if stream {
        let data = serde_json::json!({
            "choices": [{ "delta": { "content": workflow.final_text }, "finish_reason": "stop" }]
        });
        let body = format!("data: {data}\n\ndata: [DONE]\n\n");
        return Ok(Some(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .header(header::CACHE_CONTROL, "no-cache")
                .header("x-accel-buffering", "no")
                .body(axum::body::Body::from(body))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        ));
    }
    Ok(Some(Json(completion_body(&workflow)).into_response()))
}

fn completion_body(workflow: &crate::orchestrator::Workflow) -> serde_json::Value {
    serde_json::json!({
        "id": format!("chatcmpl-{}", workflow.id),
        "object": "chat.completion",
        "model": workflow.nodes.iter().rev().find_map(|node| node.model.clone()).unwrap_or_else(|| "swarm/auto".into()),
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": workflow.final_text },
            "finish_reason": "stop"
        }],
        "temu_borg": {
            "workflow_id": workflow.id,
            "status": format!("{:?}", workflow.status).to_lowercase(),
            "consensus": workflow.consensus,
            "error": workflow.error,
        }
    })
}

struct GatewayCompleter {
    state: GatewayState,
}

fn tools_requested(body: &serde_json::Value) -> bool {
    body.get("tools").and_then(|value| value.as_bool()).unwrap_or(true)
}

#[async_trait]
impl Completer for GatewayCompleter {
    async fn complete(&self, request: CompleteRequest) -> Result<CompleteResponse, String> {
        if request.cancel.load(Ordering::SeqCst) {
            return Err("cancelled".into());
        }
        // Lockdown keeps inference and read-only tools working but refuses
        // every mutating tool path.
        if request.tools
            && self.state.tools.enabled()
            && !self.state.mcp_router.lockdown().is_engaged()
        {
            return self.complete_with_tools(&request).await;
        }
        self.complete_text(&request).await
    }
}

impl GatewayCompleter {
    async fn complete_text(&self, request: &CompleteRequest) -> Result<CompleteResponse, String> {
        let aff_key = format!("wf:{}:{}", request.workflow_id, request.role.as_str());
        let mut excluded = Vec::new();
        let mut last_error = format!("no trusted node has model '{}'", request.model);
        for _ in 0..3 {
            let Some((target, guard)) = self
                .state
                .router
                .route_and_reserve(
                    &request.model,
                    crate::data::routing::RouteOptions {
                        affinity_key: Some(aff_key.clone()),
                        exclude_nodes: excluded.clone(),
                        pref: crate::link::RoutePreference::LowLatency,
                        ..Default::default()
                    },
                )
                .await
                .map_err(|error| error.to_string())?
            else {
                break;
            };
            if ensure_loaded(&self.state, &target, &request.model).await.is_err() {
                drop(guard);
                self.state.swarm.record_failure(target.node_id);
                self.state.router.clear_affinity_for_node(&target.node_id);
                excluded.push(target.node_id);
                last_error = "model could not be loaded before the first token".into();
                continue;
            }
            let body = serde_json::json!({
                "model": request.model,
                "messages": [
                    { "role": "system", "content": request.system },
                    { "role": "user", "content": request.prompt }
                ],
                "max_tokens": request.max_tokens,
                "temperature": 0.2,
                "stream": false
            });
            let result = if target.via_gateway {
                self.state
                    .proxy
                    .chat_completion_via(&target, &body, self.state.swarm.as_ref(), self.state.node_client.as_ref())
                    .await
            } else {
                self.state
                    .proxy
                    .chat_completion_reporting(&target, &body, self.state.swarm.as_ref())
                    .await
            };
            match result {
                Ok(value) => {
                    drop(guard);
                    let text = value
                        .pointer("/choices/0/message/content")
                        .and_then(|content| content.as_str())
                        .unwrap_or("")
                        .to_string();
                    if text.is_empty() {
                        self.state.swarm.record_failure(target.node_id);
                        self.state.router.clear_affinity_for_node(&target.node_id);
                        excluded.push(target.node_id);
                        last_error = "model returned an empty completion".into();
                        continue;
                    }
                    self.state.swarm.record_recovery(target.node_id);
                    let total_tokens = value
                        .pointer("/usage/total_tokens")
                        .and_then(|value| value.as_u64())
                        .unwrap_or(0) as u32;
                    return Ok(CompleteResponse {
                        text,
                        total_tokens,
                        model: request.model.clone(),
                        tools: Vec::new(),
                    });
                }
                Err(error) => {
                    drop(guard);
                    self.state.swarm.record_failure(target.node_id);
                    self.state.router.clear_affinity_for_node(&target.node_id);
                    excluded.push(target.node_id);
                    last_error = format!("upstream failed before the first token: {error}");
                }
            }
        }
        Err(last_error)
    }

    async fn complete_with_tools(&self, request: &CompleteRequest) -> Result<CompleteResponse, String> {
        let aff_key = format!("wf:{}:{}", request.workflow_id, request.role.as_str());
        let resolved = crate::data::agent::resolve_with_affinity(&self.state, "swarm", &request.model, None, Some(&aff_key))
            .await
            .map_err(|response| format!("tool runtime could not route the model: HTTP {}", response.status()))?;
        let child = format!("wf-{}", request.workflow_id.chars().filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-').take(40).collect::<String>());
        let workspace = self.state.tools.prepare_workspace(Some(&child))?;
        let messages = vec![
            serde_json::json!({"role": "system", "content": request.system}),
            serde_json::json!({"role": "user", "content": request.prompt}),
        ];
        let agent_request = crate::tools::agent::AgentRequest {
            model: request.model.clone(),
            kind: resolved.kind.clone(),
            backend_name: resolved.name.clone(),
            protocol: crate::tools::agent::ProtocolChoice::Auto,
            messages,
            workspace: workspace.clone(),
            temperature: Some(0.2),
            max_tokens: Some(u64::from(request.max_tokens)),
            timeout: self.state.request_timeout,
            need_artifact: request.need_artifact,
            // Orchestrator tasks have no interactive approval channel. Plan
            // mode offers read-only tools only, so a caller cannot mutate files
            // or run commands without a user decision.
            approval: None,
            node_id: resolved.node_id.clone(),
            node_name: resolved.node_name.clone(),
            ide_mode: crate::tools::ide_loop::IdeMode::Plan,
            max_steps: 0,
            diff_review: false,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let tools = std::sync::Arc::clone(&self.state.tools);
        let runner = tokio::spawn(async move {
            crate::tools::agent::run(tools.as_ref(), agent_request, tx).await;
        });
        let mut text = String::new();
        let mut evidence: Vec<ToolEvidence> = Vec::new();
        let mut turns = 0u32;
        while let Some(event) = rx.recv().await {
            if request.cancel.load(Ordering::SeqCst) {
                drop(rx);
                let _ = runner.await;
                return Err("cancelled".into());
            }
            match event {
                crate::tools::agent::AgentEvent::ToolRequest { id, name, status, .. } => {
                    evidence.push(ToolEvidence {
                        agent: request.role.as_str().into(),
                        id,
                        name,
                        status,
                        ok: false,
                        output: String::new(),
                        artifact_path: None,
                        verified: false,
                        preview: None,
                    });
                }
                crate::tools::agent::AgentEvent::ToolResult { id, name, ok, output, .. } => {
                    let artifact_path = output.lines().find_map(|line| line.strip_prefix("wrote ").map(str::trim).map(str::to_string));
                    let verified = ok && (output.contains("verified png") || (name == "write_file" && artifact_path.is_some()));
                    let preview = preview_png(&workspace, artifact_path.as_deref());
                    if let Some(existing) = evidence.iter_mut().rev().find(|tool| tool.id == id && tool.name == name) {
                        existing.status = if ok { "succeeded" } else { "failed" }.into();
                        existing.ok = ok;
                        existing.output = output;
                        existing.artifact_path = artifact_path;
                        existing.verified = verified;
                        existing.preview = preview;
                    } else {
                        evidence.push(ToolEvidence {
                            agent: request.role.as_str().into(),
                            id,
                            name,
                            status: if ok { "succeeded" } else { "failed" }.into(),
                            ok,
                            output,
                            artifact_path,
                            verified,
                            preview,
                        });
                    }
                }
                crate::tools::agent::AgentEvent::Done { content, turns: n, .. } => {
                    text = content;
                    turns = n as u32;
                }
                crate::tools::agent::AgentEvent::Error { message } if text.is_empty() => text = message,
                _ => {}
            }
        }
        let _ = runner.await;
        drop(resolved);
        if request.artifact == Some(crate::orchestrator::types::ArtifactKind::Qr)
            && request.need_artifact
            && !evidence.iter().any(|tool| tool.verified && tool.name == "qr_generate")
        {
            let payload = qr_payload(&request.prompt);
            let call = crate::tools::format::ToolCall::new("orch-qr", "qr_generate", serde_json::json!({"text": payload, "size": 256}));
            let policy = self.state.tools.policy_for(&workspace);
            let result = self.state.tools.execute(&policy, &call).await;
            let artifact_path = result.output.lines().find_map(|line| line.strip_prefix("wrote ").map(str::trim).map(str::to_string));
            let verified = result.ok && result.output.contains("verified png");
            let preview = preview_png(&workspace, artifact_path.as_deref());
            evidence.push(ToolEvidence {
                agent: request.role.as_str().into(),
                id: result.id,
                name: result.name,
                status: if result.ok { "succeeded" } else { "failed" }.into(),
                ok: result.ok,
                output: result.output,
                artifact_path: artifact_path.clone(),
                verified,
                preview,
            });
            if verified {
                text = format!(
                    "{text}\nqr_generate wrote {}",
                    artifact_path.unwrap_or_else(|| "a png".into())
                );
            }
        }
        if request.artifact == Some(crate::orchestrator::types::ArtifactKind::File)
            && request.need_artifact
            && !evidence.iter().any(|tool| tool.verified && tool.name == "write_file")
        {
            let file_name = file_name_from_prompt(&request.prompt);
            let call = crate::tools::format::ToolCall::new(
                "orch-file",
                "write_file",
                serde_json::json!({"path": file_name, "content": request.prompt}),
            );
            let policy = self.state.tools.policy_for(&workspace);
            let result = self.state.tools.execute(&policy, &call).await;
            let artifact_path = result.output.lines().find_map(|line| line.strip_prefix("wrote ").map(str::trim).map(str::to_string));
            let verified = result.ok && artifact_path.is_some();
            let preview = preview_png(&workspace, artifact_path.as_deref());
            evidence.push(ToolEvidence {
                agent: request.role.as_str().into(),
                id: result.id,
                name: result.name,
                status: if result.ok { "succeeded" } else { "failed" }.into(),
                ok: result.ok,
                output: result.output,
                artifact_path: artifact_path.clone(),
                verified,
                preview,
            });
            if verified {
                text = format!(
                    "{text}\nwrite_file wrote {}",
                    artifact_path.unwrap_or_else(|| "a file".into())
                );
            }
        }
        if text.trim().is_empty() && evidence.is_empty() {
            return Err("model returned an empty completion".into());
        }
        Ok(CompleteResponse { text, total_tokens: turns, model: request.model.clone(), tools: evidence })
    }
}

fn qr_payload(prompt: &str) -> String {
    if let Some(start) = prompt.find("http://").or_else(|| prompt.find("https://")) {
        let rest = &prompt[start..];
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        return rest[..end].to_string();
    }
    let trimmed = prompt.trim();
    if let Some(rest) = trimmed.rsplit_once(" for ") {
        let payload = rest.1.trim().trim_matches(|ch: char| matches!(ch, '"' | '\'' | '.'));
        if !payload.is_empty() {
            return payload.chars().take(200).collect();
        }
    }
    trimmed.chars().take(200).collect()
}

fn file_name_from_prompt(prompt: &str) -> String {
    // Derive a safe file name from the prompt: take the first meaningful
    // token, strip punctuation, and append .txt. Falls back to "task.txt".
    let candidate = prompt
        .split_whitespace()
        .find(|w| w.len() > 2 && !w.starts_with("http"))
        .unwrap_or("task");
    let clean: String = candidate
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if clean.is_empty() {
        "task.txt".to_string()
    } else {
        format!("{}.txt", clean.chars().take(40).collect::<String>())
    }
}

fn preview_png(workspace: &std::path::Path, relative: Option<&str>) -> Option<String> {
    let relative = relative?;
    if !relative.ends_with(".png") {
        return None;
    }
    let path = crate::tools::sandbox::resolve(workspace, relative).ok()?;
    let bytes = std::fs::read(&path).ok()?;
    if bytes.len() > 200_000 || crate::tools::qr::verify_png(&bytes).is_err() {
        return None;
    }
    use base64::Engine;
    Some(format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

pub async fn status(State(state): State<GatewayState>) -> Json<serde_json::Value> {
    Json(state.orchestrator.status_json())
}

pub async fn agents() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "agents": ["planner", "architect", "coder", "research", "analyst", "security", "debugging", "testing", "documentation", "judge", "synthesizer", "supervisor"]
    }))
}

pub async fn list_workflows(State(state): State<GatewayState>) -> Json<serde_json::Value> {
    let workflows: Vec<serde_json::Value> = state.orchestrator.workflows().into_iter().map(|workflow| {
        serde_json::json!({
            "id": workflow.id,
            "status": format!("{:?}", workflow.status).to_lowercase(),
            "mode": workflow.mode.to_string(),
            "prompt": workflow.prompt,
            "consensus": workflow.consensus.as_ref().map(|item| &item.verdict),
            "error": workflow.error,
        })
    }).collect();
    Json(serde_json::json!({ "workflows": workflows }))
}

pub async fn submit_task(State(state): State<GatewayState>, Json(body): Json<serde_json::Value>) -> Response {
    if !state.orchestrator.enabled() {
        return openai_error(StatusCode::SERVICE_UNAVAILABLE, "orchestrator is disabled").into_response();
    }
    let prompt = body.get("prompt").and_then(|value| value.as_str()).unwrap_or("").trim().to_string();
    if prompt.is_empty() {
        return openai_error(StatusCode::BAD_REQUEST, "prompt is required").into_response();
    }
    let mode = body.get("mode").and_then(|value| value.as_str()).and_then(OrchestratorMode::parse).unwrap_or(state.swarm.config().orchestrator.mode);
    let started = std::time::Instant::now();
    match state.orchestrator.run(
        TaskRequest {
            id: body.get("id").and_then(|value| value.as_str()).map(str::to_string),
            prompt,
            mode,
            preferred_model: body.get("model").and_then(|value| value.as_str()).map(str::to_string),
            max_tokens: body.get("max_tokens").and_then(|value| value.as_u64()).unwrap_or(512).min(4096) as u32,
            tools: tools_requested(&body),
        },
        &catalog(&state),
        &GatewayCompleter { state: state.clone() },
    ).await {
        Ok(workflow) => Json(workflow_body(&workflow, Some(started.elapsed().as_millis() as u64))).into_response(),
        Err(error) => openai_error(StatusCode::BAD_GATEWAY, error).into_response(),
    }
}

pub async fn get_task(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    match state.orchestrator.workflow(&id) {
        Some(workflow) => Json(workflow_body(&workflow, None)).into_response(),
        None => openai_error(StatusCode::NOT_FOUND, "workflow not found").into_response(),
    }
}

pub async fn cancel_task(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    if state.orchestrator.cancel(&id) {
        Json(serde_json::json!({ "id": id, "cancel": "requested" })).into_response()
    } else {
        openai_error(StatusCode::NOT_FOUND, "workflow is not running").into_response()
    }
}

pub async fn consensus(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    match state.orchestrator.workflow(&id).and_then(|workflow| workflow.consensus) {
        Some(consensus) => Json(consensus).into_response(),
        None => openai_error(StatusCode::NOT_FOUND, "no consensus for that workflow").into_response(),
    }
}

pub async fn circuit_breakers(State(state): State<GatewayState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "circuit_breakers": state.orchestrator.status_json()["circuit_breakers"] }))
}

pub async fn gpus(State(state): State<GatewayState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "gpus": state.orchestrator.status_json()["gpus"] }))
}

pub async fn metrics(State(state): State<GatewayState>) -> Json<serde_json::Value> {
    Json(state.orchestrator.status_json())
}

fn workflow_body(workflow: &crate::orchestrator::Workflow, duration_ms: Option<u64>) -> serde_json::Value {
    let active_model = workflow.nodes.iter().rev().find_map(|n| n.model.clone());
    serde_json::json!({
        "id": workflow.id,
        "status": format!("{:?}", workflow.status).to_lowercase(),
        "mode": workflow.mode.to_string(),
        "prompt": workflow.prompt,
        "final_text": workflow.final_text,
        "error": workflow.error,
        "consensus": workflow.consensus,
        "trace": workflow.trace,
        "telemetry": {
            "scope": "swarm",
            "model": active_model,
            "total_duration_ms": duration_ms,
            "agent_count": workflow.nodes.len(),
        },
        "nodes": workflow.nodes.iter().map(|node| serde_json::json!({
            "id": node.id,
            "role": node.role.as_str(),
            "state": format!("{:?}", node.state).to_lowercase(),
            "model": node.model,
            "substituted_from": node.substituted_from,
            "gpu_index": node.gpu_index,
            "placement": node.placement,
            "error": node.error,
            "verdict": node.verdict.as_ref().map(|verdict| &verdict.verdict),
            "tools": node.tools,
        })).collect::<Vec<_>>(),
    })
}
