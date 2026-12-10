//! W3C trace waterfall read API.
//!
//! Spans are written by the request path (see `crate::trace`); these handlers
//! only read. `start_ms` in the detail response is relative to the trace start
//! so the console can draw bars without knowing the wall clock.

use super::{GatewayState, api_error};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

const MAX_LIMIT: usize = 200;
const SLOW_TRACE_MS: i64 = 1500;
/// Slow traces are found by scanning a bounded recent window, then filtering.
const SLOW_SCAN_MAX: usize = 1000;

#[derive(Debug, Deserialize, Default)]
pub struct TraceQuery {
    limit: Option<usize>,
    offset: Option<usize>,
}

pub async fn list_traces(
    State(state): State<GatewayState>,
    Query(q): Query<TraceQuery>,
) -> Response {
    list(&state, q.limit, q.offset, false).await
}

pub async fn slow_traces(
    State(state): State<GatewayState>,
    Query(q): Query<TraceQuery>,
) -> Response {
    list(&state, q.limit, None, true).await
}

async fn list(
    state: &GatewayState,
    limit: Option<usize>,
    offset: Option<usize>,
    slow_only: bool,
) -> Response {
    let limit = limit
        .unwrap_or(if slow_only { 20 } else { 50 })
        .clamp(1, MAX_LIMIT);
    let offset = offset.unwrap_or(0);
    let (fetch, page_offset) = if slow_only {
        ((limit * 5).clamp(50, SLOW_SCAN_MAX), 0)
    } else {
        (limit, offset)
    };
    match state.traces.recent(fetch, page_offset).await {
        Ok(page) => {
            let total = page.total;
            let mut traces = page.traces;
            if slow_only {
                traces.retain(|trace| trace.duration_ms >= SLOW_TRACE_MS);
                traces.truncate(limit);
            }
            axum::Json(serde_json::json!({
                "traces": traces,
                "total": if slow_only { traces.len() } else { total },
                "limit": limit,
                "offset": if slow_only { 0 } else { offset },
            }))
            .into_response()
        }
        Err(error) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("trace store: {error}"),
        ),
    }
}

pub async fn get_trace(
    State(state): State<GatewayState>,
    Path(trace_id): Path<String>,
) -> Response {
    match state.traces.spans(&trace_id).await {
        Ok(spans) if spans.is_empty() => {
            api_error(StatusCode::NOT_FOUND, format!("no trace {trace_id}"))
        }
        Ok(spans) => {
            let start = spans.iter().map(|span| span.start_ms).min().unwrap_or(0);
            let rows: Vec<serde_json::Value> = spans
                .iter()
                .map(|span| {
                    serde_json::json!({
                        "trace_id": span.trace_id,
                        "span_id": span.span_id,
                        "parent_span_id": span.parent_span_id,
                        "name": span.name,
                        "node_id": span.node_id,
                        "caller_identity": span.caller_identity,
                        "status": span.status,
                        "start_ms": span.start_ms.saturating_sub(start),
                        "duration_ms": span.duration_ms,
                        "attributes": span.attributes,
                    })
                })
                .collect();
            axum::Json(serde_json::json!({
                "trace_id": trace_id,
                "spans": rows,
            }))
            .into_response()
        }
        Err(error) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("trace store: {error}"),
        ),
    }
}
