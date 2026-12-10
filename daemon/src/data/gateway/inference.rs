//! Inference gateway routes: `/v1/models`, `/v1/chat/completions`, `/v1/embeddings`, and model loading.

use super::{GatewayState, openai_error, orch_http};
use crate::control::swarm_broker::BrokerError;
use crate::data::routing::RouteTarget;
use crate::identity::NodeId;
use crate::llama::LlamaPlan;
use crate::lms::LmsError;
use crate::registry::LoadState;
use axum::body::Body;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use std::net::SocketAddr;

pub(super) async fn list_models(
    State(state): State<GatewayState>,
) -> axum::Json<serde_json::Value> {
    let local = state.swarm.identity();
    let registry = state.swarm.registry();
    let reg = registry.read().unwrap();
    let models: Vec<serde_json::Value> = reg
        .all()
        .iter()
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "object": "model",
                "owned_by": "lm-swarm",
                "loaded": m.load_state == LoadState::Loaded,
                "node": m.host_node.map(|n| n.to_hex()).unwrap_or_default(),
                "local": m.host_node == Some(local),
                "tool_calling": m.capabilities.tool_calling,
                "context_window": m.context_window,
                "memory_requirement_bytes": m.memory_requirement_bytes,
                "quantization": m.quantization.to_string(),
            })
        })
        .collect();
    axum::Json(serde_json::json!({ "object": "list", "data": models }))
}

// ---------------------------------------------------------------------------
// Inference
// ---------------------------------------------------------------------------

pub(super) async fn chat_completions(
    headers: axum::http::HeaderMap,
    caller: Option<axum::Extension<super::CallerWhois>>,
    State(state): State<GatewayState>,
    axum::extract::Json(mut req): axum::extract::Json<serde_json::Value>,
) -> Response {
    if headers.contains_key("x-swarm-local-only") {
        return match chat_completions_local_only(&state, &mut req).await {
            Ok(resp) => resp,
            Err(resp) => resp,
        };
    }
    if req.get("agent").and_then(|v| v.as_bool()).unwrap_or(false) {
        return crate::data::agent::run(state, req).await;
    }
    match orch_http::maybe_chat(&state, &mut req).await {
        Ok(Some(response)) => return response,
        Ok(None) => {}
        Err(response) => return response,
    }
    // A client that sent `tools` executes those tools itself. Translate a
    // text-only model reply into OpenAI tool_calls, and do not run them here.
    if crate::tools::harness::client_tool_list(&req).is_some() {
        return crate::tools::harness::handle(state, req).await;
    }
    let affinity_key = extract_affinity_key(&headers, &mut req);
    let caller_label = caller.map(|c| c.0.0.label.clone());
    match chat_completions_inner(&state, &mut req, affinity_key, caller_label).await {
        Ok(response) => response,
        Err(response) => response,
    }
}

/// Resolve `model: "auto"` to a real model id for the request's tier.
#[allow(clippy::result_large_err)]
fn resolve_auto_model(
    state: &GatewayState,
    preflight: &crate::data::preflight::PreflightScore,
) -> Result<String, Response> {
    let choices: Vec<crate::data::preflight::ModelChoice> = {
        let registry = state.swarm.registry();
        let reg = registry.read().unwrap();
        reg.all()
            .iter()
            .map(|m| crate::data::preflight::ModelChoice {
                id: m.id.clone(),
                memory_bytes: m.memory_requirement_bytes,
                context_window: m.context_window,
                loaded: m.load_state == LoadState::Loaded,
            })
            .collect()
    };
    crate::data::preflight::choose_model_for_tier(
        preflight.tier,
        preflight.estimated_tokens,
        &choices,
    )
    .ok_or_else(|| {
        openai_error(
            StatusCode::NOT_FOUND,
            format!(
                "model 'auto' found no {} model that can hold ~{} tokens",
                preflight.tier, preflight.estimated_tokens
            ),
        )
        .into_response()
    })
}

fn extract_affinity_key(
    headers: &axum::http::HeaderMap,
    req: &mut serde_json::Value,
) -> Option<String> {
    for h in ["x-affinity-key", "x-session-id", "x-pipeline-stage-key"] {
        if let Some(val) = headers
            .get(h)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(val.to_string());
        }
    }
    let mut found = None;
    if let Some(obj) = req.as_object_mut() {
        for k in ["affinity_key", "session_id", "pipeline_stage_key"] {
            if let Some(v) = obj.remove(k)
                && found.is_none()
                && let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty())
            {
                found = Some(s.to_string());
            }
        }
    }
    found
}

#[allow(clippy::result_large_err)]
async fn chat_completions_local_only(
    state: &GatewayState,
    req: &mut serde_json::Value,
) -> Result<Response, Response> {
    let model = req
        .get("model")
        .and_then(|m| m.as_str())
        .filter(|m| !m.is_empty())
        .ok_or_else(|| {
            openai_error(StatusCode::BAD_REQUEST, "missing field `model`").into_response()
        })?
        .to_string();
    let is_stream = req.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    let self_id = state.swarm.identity();
    let self_info = state.swarm.node_info(&self_id);
    if self_info
        .as_ref()
        .is_some_and(|n| n.draining || !n.accepting_workloads || n.suspended)
    {
        return Err(openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "node is draining; refusing new dispatches",
        )
        .into_response());
    }
    let node_limit = self_info
        .as_ref()
        .and_then(|n| n.max_concurrency)
        .unwrap_or_else(|| state.swarm.scheduler().concurrency_limit());
    let guard = state
        .swarm
        .vram_broker()
        .try_acquire_request_guard(self_id, model.clone(), node_limit)
        .ok_or_else(|| {
            openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "local node concurrency limit reached",
            )
            .into_response()
        })?;
    let api_port = self_info
        .map(|n| n.api_port)
        .filter(|&p| p != 0)
        .unwrap_or_else(|| state.swarm.config().gateway.bind_addr.port());
    let api_addr = SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        api_port,
    );
    let target = RouteTarget {
        node_id: self_id,
        inference_addr: state.swarm.config().node.effective_inference_base(),
        api_addr,
        backup_inference_addrs: Vec::new(),
        backup_api_addrs: Vec::new(),
        selected_endpoint: Some(api_addr),
        model: model.clone(),
        mode: crate::data::routing::RoutingMode::ModelAffinity,
        score: 1.0,
        reason: "local-only gateway proxy".into(),
        via_gateway: false,
        affinity_hit: false,
        warm: true,
        link_penalty: None,
    };
    if let Err(resp) = ensure_loaded(state, &target, &model).await {
        drop(guard);
        return Err(resp);
    }
    if is_stream {
        let body = state
            .proxy
            .stream_chat_completion(&target, req)
            .await
            .map_err(gateway_error)?;
        let stream = body.into_data_stream().map(move |item| {
            let _guard = &guard;
            item
        });
        Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .header("x-accel-buffering", "no")
            .header("x-swarm-node-id", self_id.to_hex())
            .body(Body::from_stream(stream))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
    } else {
        let value = state
            .proxy
            .chat_completion(&target, req)
            .await
            .map_err(gateway_error)?;
        drop(guard);
        let mut resp = axum::Json(value).into_response();
        if let Ok(hv) = header::HeaderValue::from_str(&self_id.to_hex()) {
            resp.headers_mut().insert("x-swarm-node-id", hv);
        }
        Ok(resp)
    }
}

#[allow(clippy::result_large_err)]
async fn chat_completions_inner(
    state: &GatewayState,
    req: &mut serde_json::Value,
    affinity_key: Option<String>,
    caller_label: Option<String>,
) -> Result<Response, Response> {
    // Resolve `swarm/<role>` aliases and `model: "auto"`, then require a model
    // the swarm actually has. An explicit model id is never rewritten.
    let requested = req
        .get("model")
        .and_then(|m| m.as_str())
        .filter(|m| !m.is_empty())
        .ok_or_else(|| {
            openai_error(StatusCode::BAD_REQUEST, "missing field `model`").into_response()
        })?
        .to_string();
    let auto_tier = (requested == "auto").then(|| crate::data::preflight::classify_request(req));
    let required_role = requested.strip_prefix("swarm/").map(str::to_string);
    let model = match (&auto_tier, required_role.as_deref()) {
        (Some(preflight), _) => resolve_auto_model(state, preflight)?,
        (None, Some(role)) => state
            .swarm
            .registry()
            .read()
            .unwrap()
            .candidates_for_role(role)
            .first()
            .map(|m| m.id.clone())
            .ok_or_else(|| {
                openai_error(
                    StatusCode::NOT_FOUND,
                    format!("no model assigned to role {requested}"),
                )
                .into_response()
            })?,
        (None, None) => requested,
    };
    let tier_label = auto_tier.as_ref().map(|p| p.tier.as_str().to_string());
    if let Some(preflight) = &auto_tier {
        tracing::info!(
            tier = preflight.tier.as_str(),
            estimated_tokens = preflight.estimated_tokens,
            model = %model,
            "auto routing pre-flight"
        );
    }
    let is_stream = req.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    req["model"] = serde_json::json!(model);

    if let Some(plan) = state.llama.plan_for(&model, &state.swarm) {
        return llama_chat(state, &plan, req, is_stream).await;
    }

    let heavy_context = req
        .get("messages")
        .and_then(|m| m.as_array())
        .is_some_and(|arr| arr.iter().map(|m| m.to_string().len()).sum::<usize>() > 16_384);

    let mut exclude_nodes: Vec<NodeId> = Vec::new();
    let mut last_err_resp: Option<Response> = None;
    let mut failed_prev_node: Option<(String, String)> = None;
    let self_id = state.swarm.identity();
    let self_hex = self_id.to_hex();
    let self_name = state
        .swarm
        .node_info(&self_id)
        .map(|n| n.name)
        .unwrap_or_else(|| self_hex[..8.min(self_hex.len())].to_string());

    for attempt in 0..3 {
        let opts = crate::data::routing::RouteOptions {
            affinity_key: affinity_key.clone(),
            required_role: required_role.clone(),
            heavy_context,
            exclude_nodes: exclude_nodes.clone(),
            interactive: is_stream,
            ..Default::default()
        };
        let routed = state
            .router
            .route_and_reserve(&model, opts)
            .await
            .map_err(|e| {
                openai_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("routing error: {e}"),
                )
                .into_response()
            })?;

        let Some((target, guard)) = routed else {
            if let Some(resp) = last_err_resp {
                return Err(resp);
            }
            return Err(openai_error(
                StatusCode::NOT_FOUND,
                format!("no trusted node has model '{model}'"),
            )
            .into_response());
        };

        if let Err(err_resp) = ensure_loaded(state, &target, &model).await {
            drop(guard);
            state.swarm.record_failure(target.node_id);
            state.router.clear_affinity_for_node(&target.node_id);
            exclude_nodes.push(target.node_id);
            last_err_resp = Some(err_resp);
            continue;
        }

        tracing::info!(
            model = %model,
            node = %target.node_id,
            score = target.score,
            via_gateway = target.via_gateway,
            affinity_hit = target.affinity_hit,
            attempt,
            "routing request"
        );

        let store = state.swarm.store();
        let (log_model, log_node, log_score, log_reason) = (
            model.clone(),
            target.node_id,
            target.score,
            target.reason.clone(),
        );
        tokio::task::spawn_blocking(move || {
            if let Err(e) = store.record_routing_decision(
                &uuid::Uuid::new_v4().to_string(),
                &log_model,
                &log_node,
                log_score,
                &log_reason,
            ) {
                tracing::warn!(error = %e, "failed to record routing decision");
            }
            if let Err(e) = store.prune_routing_log(10_000) {
                tracing::warn!(error = %e, "failed to prune routing log");
            }
        });

        let failover_flag = if attempt > 0 { "true" } else { "false" };
        let aff_flag = if target.affinity_hit { "true" } else { "false" };
        let node_hex = target.node_id.to_hex();
        let node_name = state
            .swarm
            .node_info(&target.node_id)
            .map(|n| n.name)
            .unwrap_or_default();

        if attempt > 0
            && let Some((prev_id, prev_name)) = failed_prev_node.as_ref()
        {
            state
                .mcp_router
                .tail_hub()
                .publish(crate::ide::tail::SwarmTailEvent {
                    seq: 0,
                    timestamp_ms: 0,
                    kind: "node_failover".into(),
                    source_node: prev_name.clone(),
                    target_node: node_name.clone(),
                    source_node_id: Some(prev_id.clone()),
                    target_node_id: Some(node_hex.clone()),
                    traffic_type: Some("failover".into()),
                    model: Some(model.clone()),
                    tool_name: None,
                    tool: None,
                    stage_id: None,
                    run_id: None,
                    status: "running".into(),
                    exit_code: None,
                    latency_ms: None,
                    stdout: None,
                    stderr: None,
                    message: Some(format!("failover {} -> {}", prev_name, node_name)),
                    tier: tier_label.clone(),
                    caller_identity: caller_label.clone(),
                    link_penalty: target.link_penalty.clone(),
                });
        }

        let dispatch_started = std::time::Instant::now();
        state
            .mcp_router
            .tail_hub()
            .publish(crate::ide::tail::SwarmTailEvent {
                seq: 0,
                timestamp_ms: 0,
                kind: "inference_dispatch".into(),
                source_node: self_name.clone(),
                target_node: node_name.clone(),
                source_node_id: Some(self_hex.clone()),
                target_node_id: Some(node_hex.clone()),
                traffic_type: Some("inference".into()),
                model: Some(model.clone()),
                tool_name: None,
                tool: None,
                stage_id: None,
                run_id: None,
                status: "running".into(),
                exit_code: None,
                latency_ms: None,
                stdout: None,
                stderr: None,
                message: Some(format!("inference {}", model)),
                tier: tier_label.clone(),
                caller_identity: caller_label.clone(),
                link_penalty: target.link_penalty.clone(),
            });

        if is_stream {
            let stream_res = if target.via_gateway {
                state
                    .proxy
                    .stream_chat_completion_via(
                        &target,
                        req,
                        state.swarm.as_ref(),
                        state.node_client.as_ref(),
                    )
                    .await
            } else {
                state
                    .proxy
                    .stream_chat_completion_reporting(&target, req, state.swarm.as_ref())
                    .await
            };
            match stream_res {
                Ok(body) => {
                    state.swarm.record_recovery(target.node_id);
                    let stream = body.into_data_stream().map(move |item| {
                        let _guard = &guard;
                        item
                    });
                    return Ok(Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .header(header::CACHE_CONTROL, "no-cache")
                        .header("x-accel-buffering", "no")
                        .header("x-swarm-node-id", node_hex)
                        .header("x-swarm-node-name", node_name)
                        .header("x-swarm-affinity-hit", aff_flag)
                        .header("x-swarm-failover", failover_flag)
                        .body(Body::from_stream(stream))
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()));
                }
                Err(err) => {
                    let err_ms = dispatch_started.elapsed().as_millis() as u64;
                    state
                        .mcp_router
                        .tail_hub()
                        .publish(crate::ide::tail::SwarmTailEvent {
                            seq: 0,
                            timestamp_ms: 0,
                            kind: "inference_error".into(),
                            source_node: self_name.clone(),
                            target_node: node_name.clone(),
                            source_node_id: Some(self_hex.clone()),
                            target_node_id: Some(node_hex.clone()),
                            traffic_type: Some("failover".into()),
                            model: Some(model.clone()),
                            tool_name: None,
                            tool: None,
                            stage_id: None,
                            run_id: None,
                            status: "error".into(),
                            exit_code: Some(1),
                            latency_ms: Some(err_ms),
                            stdout: None,
                            stderr: Some(err.to_string()),
                            message: None,
                            tier: tier_label.clone(),
                            caller_identity: caller_label.clone(),
                            link_penalty: target.link_penalty.clone(),
                        });
                    failed_prev_node = Some((node_hex, node_name));
                    drop(guard);
                    state.swarm.record_failure(target.node_id);
                    state.router.clear_affinity_for_node(&target.node_id);
                    exclude_nodes.push(target.node_id);
                    last_err_resp = Some(gateway_error(err));
                }
            }
        } else {
            let chat_res = if target.via_gateway {
                state
                    .proxy
                    .chat_completion_via(
                        &target,
                        req,
                        state.swarm.as_ref(),
                        state.node_client.as_ref(),
                    )
                    .await
            } else {
                state
                    .proxy
                    .chat_completion_reporting(&target, req, state.swarm.as_ref())
                    .await
            };
            drop(guard);
            match chat_res {
                Ok(value) => {
                    let done_ms = dispatch_started.elapsed().as_millis() as u64;
                    state
                        .mcp_router
                        .tail_hub()
                        .publish(crate::ide::tail::SwarmTailEvent {
                            seq: 0,
                            timestamp_ms: 0,
                            kind: "inference_complete".into(),
                            source_node: self_name.clone(),
                            target_node: node_name.clone(),
                            source_node_id: Some(self_hex.clone()),
                            target_node_id: Some(node_hex.clone()),
                            traffic_type: Some("inference".into()),
                            model: Some(model.clone()),
                            tool_name: None,
                            tool: None,
                            stage_id: None,
                            run_id: None,
                            status: "ok".into(),
                            exit_code: Some(0),
                            latency_ms: Some(done_ms),
                            stdout: None,
                            stderr: None,
                            message: Some(format!("inference {} ({done_ms}ms)", model)),
                            tier: tier_label.clone(),
                            caller_identity: caller_label.clone(),
                            link_penalty: target.link_penalty.clone(),
                        });
                    state.swarm.record_recovery(target.node_id);
                    let mut resp = axum::Json(value).into_response();
                    if let Ok(hv) = header::HeaderValue::from_str(&node_hex) {
                        resp.headers_mut().insert("x-swarm-node-id", hv);
                    }
                    if let Ok(hv) = header::HeaderValue::from_str(&node_name) {
                        resp.headers_mut().insert("x-swarm-node-name", hv);
                    }
                    resp.headers_mut().insert(
                        "x-swarm-affinity-hit",
                        header::HeaderValue::from_static(aff_flag),
                    );
                    resp.headers_mut().insert(
                        "x-swarm-failover",
                        header::HeaderValue::from_static(failover_flag),
                    );
                    return Ok(resp);
                }
                Err(err) => {
                    let err_ms = dispatch_started.elapsed().as_millis() as u64;
                    state
                        .mcp_router
                        .tail_hub()
                        .publish(crate::ide::tail::SwarmTailEvent {
                            seq: 0,
                            timestamp_ms: 0,
                            kind: "inference_error".into(),
                            source_node: self_name.clone(),
                            target_node: node_name.clone(),
                            source_node_id: Some(self_hex.clone()),
                            target_node_id: Some(node_hex.clone()),
                            traffic_type: Some("failover".into()),
                            model: Some(model.clone()),
                            tool_name: None,
                            tool: None,
                            stage_id: None,
                            run_id: None,
                            status: "error".into(),
                            exit_code: Some(1),
                            latency_ms: Some(err_ms),
                            stdout: None,
                            stderr: Some(err.to_string()),
                            message: None,
                            tier: tier_label.clone(),
                            caller_identity: caller_label.clone(),
                            link_penalty: target.link_penalty.clone(),
                        });
                    failed_prev_node = Some((node_hex, node_name));
                    state.swarm.record_failure(target.node_id);
                    state.router.clear_affinity_for_node(&target.node_id);
                    exclude_nodes.push(target.node_id);
                    last_err_resp = Some(gateway_error(err));
                }
            }
        }
    }

    Err(last_err_resp.unwrap_or_else(|| {
        openai_error(StatusCode::BAD_GATEWAY, "all candidate swarm nodes failed").into_response()
    }))
}

/// Do not forward upstream error bodies verbatim: they can echo prompt text.
fn gateway_error(e: LmsError) -> Response {
    let status = match e {
        LmsError::ApiError(404, _) => StatusCode::NOT_FOUND,
        LmsError::TimedOut => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::BAD_GATEWAY,
    };
    tracing::warn!(error = %e, "inference proxy failed");
    openai_error(status, "upstream LM Studio request failed").into_response()
}

#[allow(clippy::result_large_err)]
async fn llama_chat(
    state: &GatewayState,
    plan: &LlamaPlan,
    req: &serde_json::Value,
    is_stream: bool,
) -> Result<Response, Response> {
    let argv = plan.argv.as_ref().ok_or_else(|| {
        openai_error(StatusCode::SERVICE_UNAVAILABLE, plan.reason.clone()).into_response()
    })?;
    state
        .llama
        .ensure_started(argv)
        .map_err(|e| openai_error(StatusCode::SERVICE_UNAVAILABLE, e).into_response())?;
    let target = RouteTarget {
        node_id: state.swarm.identity(),
        inference_addr: format!("http://127.0.0.1:{}", state.llama.listen_port),
        api_addr: SocketAddr::from(([127, 0, 0, 1], state.llama.listen_port)),
        backup_inference_addrs: Vec::new(),
        backup_api_addrs: Vec::new(),
        selected_endpoint: None,
        model: req
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string(),
        mode: crate::data::routing::RoutingMode::ModelAffinity,
        score: 1.0,
        reason: plan.reason.clone(),
        via_gateway: false,
        affinity_hit: false,
        warm: true,
        link_penalty: None,
    };
    if is_stream {
        let body = state
            .proxy
            .stream_chat_completion(&target, req)
            .await
            .map_err(gateway_error)?;
        Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .header("x-accel-buffering", "no")
            .body(body)
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
    } else {
        let value = state
            .proxy
            .chat_completion(&target, req)
            .await
            .map_err(gateway_error)?;
        Ok(axum::Json(value).into_response())
    }
}

pub(super) async fn embeddings(
    headers: axum::http::HeaderMap,
    State(state): State<GatewayState>,
    axum::extract::Json(mut req): axum::extract::Json<serde_json::Value>,
) -> Response {
    let requested = match req
        .get("model")
        .and_then(|m| m.as_str())
        .filter(|m| !m.is_empty())
    {
        Some(model) => model.to_string(),
        None => {
            return openai_error(StatusCode::BAD_REQUEST, "missing field `model`").into_response();
        }
    };
    let model = match requested.strip_prefix("swarm/") {
        Some(role) => match state
            .swarm
            .registry()
            .read()
            .unwrap()
            .candidates_for_role(role)
            .first()
            .map(|m| m.id.clone())
        {
            Some(id) => id,
            None => {
                return openai_error(
                    StatusCode::NOT_FOUND,
                    format!("no model assigned to role {requested}"),
                )
                .into_response();
            }
        },
        None => requested,
    };
    req["model"] = serde_json::json!(model);

    if headers.contains_key("x-swarm-local-only") {
        let self_id = state.swarm.identity();
        let self_info = state.swarm.node_info(&self_id);
        if self_info
            .as_ref()
            .is_some_and(|n| n.draining || !n.accepting_workloads || n.suspended)
        {
            return openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "node is draining; refusing new dispatches",
            )
            .into_response();
        }
        let node_limit = self_info
            .as_ref()
            .and_then(|n| n.max_concurrency)
            .unwrap_or_else(|| state.swarm.scheduler().concurrency_limit());
        let Some(_guard) =
            state
                .swarm
                .vram_broker()
                .try_acquire_request_guard(self_id, model.clone(), node_limit)
        else {
            return openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "local node concurrency limit reached",
            )
            .into_response();
        };
        let api_port = self_info
            .map(|n| n.api_port)
            .filter(|&p| p != 0)
            .unwrap_or_else(|| state.swarm.config().gateway.bind_addr.port());
        let api_addr = SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            api_port,
        );
        let target = RouteTarget {
            node_id: self_id,
            inference_addr: state.swarm.config().node.effective_inference_base(),
            api_addr,
            backup_inference_addrs: Vec::new(),
            backup_api_addrs: Vec::new(),
            selected_endpoint: Some(api_addr),
            model: model.clone(),
            mode: crate::data::routing::RoutingMode::ModelAffinity,
            score: 1.0,
            reason: "local-only embeddings proxy".into(),
            via_gateway: false,
            affinity_hit: false,
            warm: true,
            link_penalty: None,
        };
        if let Err(response) = ensure_loaded(&state, &target, &model).await {
            return response;
        }
        return match state
            .proxy
            .embeddings_reporting(&target, &req, state.swarm.as_ref())
            .await
        {
            Ok(value) => axum::Json(value).into_response(),
            Err(e) => gateway_error(e),
        };
    }

    if let Some(plan) = state.llama.plan_for(&model, &state.swarm) {
        let argv = match plan.argv.as_ref() {
            Some(argv) => argv.clone(),
            None => {
                return openai_error(StatusCode::SERVICE_UNAVAILABLE, plan.reason).into_response();
            }
        };
        if let Err(e) = state.llama.ensure_started(&argv) {
            return openai_error(StatusCode::SERVICE_UNAVAILABLE, e).into_response();
        }
        let target = RouteTarget {
            node_id: state.swarm.identity(),
            inference_addr: format!("http://127.0.0.1:{}", state.llama.listen_port),
            api_addr: SocketAddr::from(([127, 0, 0, 1], state.llama.listen_port)),
            backup_inference_addrs: Vec::new(),
            backup_api_addrs: Vec::new(),
            selected_endpoint: None,
            model: model.clone(),
            mode: crate::data::routing::RoutingMode::ModelAffinity,
            score: 1.0,
            reason: plan.reason,
            via_gateway: false,
            affinity_hit: false,
            warm: true,
            link_penalty: None,
        };
        return match state.proxy.embeddings(&target, &req).await {
            Ok(value) => axum::Json(value).into_response(),
            Err(e) => gateway_error(e),
        };
    }
    let (target, _guard) = match state
        .router
        .route_and_reserve(&model, Default::default())
        .await
    {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            return openai_error(
                StatusCode::NOT_FOUND,
                format!("no trusted node has model '{model}'"),
            )
            .into_response();
        }
        Err(e) => {
            return openai_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("routing error: {e}"),
            )
            .into_response();
        }
    };
    if let Err(response) = ensure_loaded(&state, &target, &model).await {
        return response;
    }
    let res = if target.via_gateway {
        state
            .proxy
            .embeddings_via(
                &target,
                &req,
                state.swarm.as_ref(),
                state.node_client.as_ref(),
            )
            .await
    } else {
        state
            .proxy
            .embeddings_reporting(&target, &req, state.swarm.as_ref())
            .await
    };
    match res {
        Ok(value) => axum::Json(value).into_response(),
        Err(e) => gateway_error(e),
    }
}

/// Make sure `model` is loaded on `target`, asking the node's own broker to
/// load it (evicting idle residents) when it is not.
#[allow(clippy::result_large_err)]
pub async fn ensure_loaded(
    state: &GatewayState,
    target: &RouteTarget,
    model: &str,
) -> Result<(), Response> {
    // The registry's view is refreshed continuously; trust it when it says
    // the model is already resident, otherwise ask the node.
    let known_loaded = state
        .swarm
        .registry()
        .read()
        .unwrap()
        .is_loaded_on(model, &target.node_id);
    if known_loaded {
        return Ok(());
    }
    if target.node_id == state.swarm.identity() {
        return match state
            .swarm
            .vram_broker()
            .ensure_model(
                target.node_id,
                model,
                state.lms.as_ref(),
                state.hardware.as_ref(),
            )
            .await
        {
            Ok(_) => {
                let registry = state.swarm.registry();
                let mut reg = registry.write().unwrap();
                reg.set_load_state(model, target.node_id, LoadState::Loaded);
                Ok(())
            }
            Err(e) => Err(broker_error(BrokerError::Unavailable(e.to_string()))),
        };
    }
    let mut addrs = Vec::with_capacity(1 + target.backup_api_addrs.len());
    addrs.push(target.api_addr);
    for backup in &target.backup_api_addrs {
        if *backup != target.api_addr {
            addrs.push(*backup);
        }
    }
    let mut last_err = None;
    for (idx, addr) in addrs.iter().enumerate() {
        match state
            .node_client
            .ensure_loaded(target.node_id, *addr, model)
            .await
        {
            Ok(()) => {
                // The tick that refreshes load state may be seconds away.
                let registry = state.swarm.registry();
                let mut reg = registry.write().unwrap();
                reg.set_load_state(model, target.node_id, LoadState::Loaded);
                return Ok(());
            }
            Err(e @ BrokerError::Unavailable(_)) if idx + 1 < addrs.len() => {
                state.swarm.record_endpoint_observation(
                    target.node_id,
                    *addr,
                    false,
                    None,
                    None,
                    None,
                    None,
                    Some(e.to_string()),
                );
                last_err = Some(e);
            }
            Err(e) => {
                last_err = Some(e);
                break;
            }
        }
    }
    Err(broker_error(last_err.expect("at least one attempt")))
}

fn broker_error(e: BrokerError) -> Response {
    let status = match &e {
        BrokerError::TimedOut(_) => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    tracing::warn!(error = %e, "could not make model ready on node");
    openai_error(status, format!("model could not be loaded: {e}")).into_response()
}
