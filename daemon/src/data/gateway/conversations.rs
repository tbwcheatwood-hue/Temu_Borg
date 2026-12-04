//! Gateway API routes for SQLite conversation persistence, one-click
//! compaction, and GPU-aware context budget inspection.

use super::{api_error, api_error_with_category, ensure_loaded, GatewayState};
use crate::registry::LoadState;
use crate::store::{CompactOutcome, StoredConversation, StoredMessage, UpsertOutcome};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

const MAX_CONVERSATION_ID_LEN: usize = 128;
const MAX_MESSAGES_PER_CONVERSATION: usize = 2000;
const DEFAULT_PRESERVE_RECENT: usize = 6;
const MIN_PRESERVE_RECENT: usize = 2;

struct CompactionGuard {
    set: Arc<Mutex<HashSet<String>>>,
    id: String,
}

impl CompactionGuard {
    fn acquire(set: &Arc<Mutex<HashSet<String>>>, id: &str) -> Option<Self> {
        let mut guard = set.lock().expect("compaction lock poisoned");
        if guard.contains(id) {
            return None;
        }
        guard.insert(id.to_string());
        Some(Self {
            set: Arc::clone(set),
            id: id.to_string(),
        })
    }
}

impl Drop for CompactionGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.set.lock() {
            guard.remove(&self.id);
        }
    }
}

fn validate_id(id: &str) -> Result<(), String> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_CONVERSATION_ID_LEN {
        return Err("conversation id must be 1..128 characters".into());
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains("..") {
        return Err("conversation id must not contain path traversal".into());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err("conversation id contains unsupported characters".into());
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct UpsertConversationRequest {
    pub id: Option<String>,
    pub title: Option<String>,
    #[serde(default)]
    pub title_edited: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub meta: Option<serde_json::Value>,
    #[serde(default)]
    pub compaction_summary: Option<String>,
    #[serde(default)]
    pub compacted_count: usize,
    #[serde(default)]
    pub version: Option<i64>,
    #[serde(default)]
    pub expected_version: Option<i64>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
    #[serde(default)]
    pub messages: Vec<StoredMessage>,
}

fn into_stored(id: String, req: UpsertConversationRequest) -> Result<StoredConversation, String> {
    validate_id(&id)?;
    if req.messages.len() > MAX_MESSAGES_PER_CONVERSATION {
        return Err(format!(
            "conversation exceeds max {} messages",
            MAX_MESSAGES_PER_CONVERSATION
        ));
    }
    let now = chrono::Utc::now().timestamp_millis();
    let title = req
        .title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "New chat".into());
    Ok(StoredConversation {
        id,
        title,
        title_edited: req.title_edited,
        pinned: req.pinned,
        meta: req.meta,
        compaction_summary: req.compaction_summary,
        compacted_count: req.compacted_count,
        version: req.version.unwrap_or(1).max(1),
        created_at: req.created_at.unwrap_or(now),
        updated_at: req.updated_at.unwrap_or(now),
        messages: req.messages,
    })
}

pub async fn list_conversations(State(state): State<GatewayState>) -> Response {
    let store = state.swarm.store();
    match store.run_blocking(|s| s.list_conversations()).await {
        Ok(conversations) => Json(serde_json::json!({ "conversations": conversations })).into_response(),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub async fn get_conversation(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Response {
    if let Err(msg) = validate_id(&id) {
        return api_error(StatusCode::BAD_REQUEST, msg);
    }
    let store = state.swarm.store();
    let id_c = id.clone();
    match store.run_blocking(move |s| s.get_conversation(&id_c)).await {
        Ok(Some(conv)) => Json(conv).into_response(),
        Ok(None) => api_error(StatusCode::NOT_FOUND, "conversation not found"),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub async fn create_conversation(
    State(state): State<GatewayState>,
    Json(req): Json<UpsertConversationRequest>,
) -> Response {
    let id = req
        .id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let expected = req.expected_version;
    let conv = match into_stored(id, req) {
        Ok(c) => c,
        Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
    };
    upsert_inner(&state, conv, expected).await
}

pub async fn put_conversation(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    Json(req): Json<UpsertConversationRequest>,
) -> Response {
    let expected = req.expected_version;
    let conv = match into_stored(id, req) {
        Ok(c) => c,
        Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
    };
    upsert_inner(&state, conv, expected).await
}

async fn upsert_inner(
    state: &GatewayState,
    conv: StoredConversation,
    expected_version: Option<i64>,
) -> Response {
    let store = state.swarm.store();
    match store
        .run_blocking(move |s| s.upsert_conversation(&conv, expected_version))
        .await
    {
        Ok(UpsertOutcome::Saved(saved)) => Json(saved).into_response(),
        Ok(UpsertOutcome::VersionConflict { current }) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": {
                    "message": "conversation version conflict",
                    "type": "gateway_error",
                    "category": "version_conflict",
                    "code": 409
                },
                "current": current
            })),
        )
            .into_response(),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub async fn delete_conversation(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Response {
    if let Err(msg) = validate_id(&id) {
        return api_error(StatusCode::BAD_REQUEST, msg);
    }
    let store = state.swarm.store();
    let id_c = id.clone();
    match store.run_blocking(move |s| s.delete_conversation(&id_c)).await {
        Ok(deleted) => Json(serde_json::json!({ "ok": true, "deleted": deleted })).into_response(),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub async fn clear_conversations(State(state): State<GatewayState>) -> Response {
    let store = state.swarm.store();
    match store.run_blocking(|s| s.clear_conversations()).await {
        Ok(deleted) => Json(serde_json::json!({ "ok": true, "deleted": deleted })).into_response(),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Debug, Deserialize)]
pub struct CompactRequest {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub preserve_recent: Option<usize>,
    #[serde(default)]
    pub expected_version: Option<i64>,
}

pub async fn compact_conversation(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    Json(req): Json<CompactRequest>,
) -> Response {
    if let Err(msg) = validate_id(&id) {
        return api_error(StatusCode::BAD_REQUEST, msg);
    }
    let Some(_guard) = CompactionGuard::acquire(&state.compacting_conversations, &id) else {
        return api_error_with_category(
            StatusCode::CONFLICT,
            "compaction_in_progress",
            "compaction is already running for this conversation",
        );
    };

    let preserve_recent = req
        .preserve_recent
        .unwrap_or(DEFAULT_PRESERVE_RECENT)
        .max(MIN_PRESERVE_RECENT);

    let store = state.swarm.store();
    let id_c = id.clone();
    let conv = match store.run_blocking(move |s| s.get_conversation(&id_c)).await {
        Ok(Some(c)) => c,
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "conversation not found"),
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    if let Some(exp) = req.expected_version
        && exp != conv.version
    {
        return api_error_with_category(
            StatusCode::CONFLICT,
            "version_conflict",
            "conversation changed before compaction",
        );
    }

    if conv.messages.len() <= preserve_recent {
        return api_error(
            StatusCode::BAD_REQUEST,
            format!(
                "conversation has {} messages; need more than {preserve_recent} to compact",
                conv.messages.len()
            ),
        );
    }

    let split_at = conv.messages.len() - preserve_recent;
    let older = &conv.messages[..split_at];

    let model = resolve_compaction_model(&state, req.model.as_deref(), conv.meta.as_ref());
    let Some(model) = model else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no active model available to summarize conversation",
        );
    };

    let target = match state.router.route(&model).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return api_error(
                StatusCode::NOT_FOUND,
                format!("no trusted node has model '{model}' for compaction"),
            );
        }
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    if let Err(err_resp) = ensure_loaded(&state, &target, &model).await {
        return err_resp;
    }

    let transcript = build_compaction_transcript(older, conv.compaction_summary.as_deref());
    let prompt_body = serde_json::json!({
        "model": model,
        "messages": [
            {
                "role": "system",
                "content": "You are a technical conversation compactor. Summarize the earlier conversation turns concisely and accurately. You MUST preserve: (1) key technical details and architecture facts, (2) unresolved tasks, errors, and open questions, (3) decisions made, (4) exact file paths, symbols, commands, and code references, and (5) tool execution outcomes and pending operations. Output plain structured Markdown without filler."
            },
            {
                "role": "user",
                "content": transcript
            }
        ],
        "temperature": 0.1,
        "max_tokens": 1024,
        "stream": false
    });

    let completion = if target.via_gateway {
        state
            .proxy
            .chat_completion_via(&target, &prompt_body, state.swarm.as_ref(), state.node_client.as_ref())
            .await
    } else {
        state
            .proxy
            .chat_completion_reporting(&target, &prompt_body, state.swarm.as_ref())
            .await
    };

    let response_json = match completion {
        Ok(v) => v,
        Err(e) => {
            return api_error(
                StatusCode::BAD_GATEWAY,
                format!("compaction summarization failed (original conversation preserved): {e}"),
            );
        }
    };

    let summary = response_json
        .pointer("/choices/0/message/content")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    if summary.is_empty() {
        return api_error(
            StatusCode::BAD_GATEWAY,
            "model returned an empty compaction summary (original conversation preserved)",
        );
    }

    let id_c2 = id.clone();
    let expected = Some(conv.version);
    match store
        .run_blocking(move |s| s.compact_conversation(&id_c2, &summary, preserve_recent, expected))
        .await
    {
        Ok(CompactOutcome::Compacted(updated)) => Json(updated).into_response(),
        Ok(CompactOutcome::NothingToCompact) => {
            api_error(StatusCode::BAD_REQUEST, "nothing to compact")
        }
        Ok(CompactOutcome::NotFound) => api_error(StatusCode::NOT_FOUND, "conversation not found"),
        Ok(CompactOutcome::VersionConflict { current }) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": {
                    "message": "conversation changed during compaction",
                    "type": "gateway_error",
                    "category": "version_conflict",
                    "code": 409
                },
                "current": current
            })),
        )
            .into_response(),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn resolve_compaction_model(
    state: &GatewayState,
    requested: Option<&str>,
    conv_meta: Option<&serde_json::Value>,
) -> Option<String> {
    let clean = |s: &str| {
        let t = s.trim();
        if t.is_empty() || t.starts_with("(auto") || t == "swarm/auto" {
            None
        } else {
            Some(t.to_string())
        }
    };
    if let Some(m) = requested.and_then(clean) {
        return Some(m);
    }
    if let Some(m) = conv_meta
        .and_then(|v| v.get("model"))
        .and_then(|v| v.as_str())
        .and_then(clean)
    {
        return Some(m);
    }
    let reg = state.swarm.registry();
    let guard = reg.read().unwrap();
    guard
        .all()
        .into_iter()
        .find(|m| m.load_state == LoadState::Loaded)
        .or_else(|| guard.all().into_iter().next())
        .map(|m| m.id.clone())
}

fn build_compaction_transcript(messages: &[StoredMessage], prior_summary: Option<&str>) -> String {
    const MAX_TRANSCRIPT_CHARS: usize = 36_000;
    let mut parts = Vec::new();
    if let Some(prev) = prior_summary.filter(|s| !s.trim().is_empty()) {
        parts.push(format!("[Prior Summary]\n{}\n", prev.trim()));
    }
    for (idx, msg) in messages.iter().enumerate() {
        let snippet = if msg.content.len() > 2500 {
            let mut end = 2500;
            while !msg.content.is_char_boundary(end) && end > 0 {
                end -= 1;
            }
            format!("{}...[truncated]", &msg.content[..end])
        } else {
            msg.content.clone()
        };
        parts.push(format!("[Turn {} · {}]\n{}", idx + 1, msg.role, snippet));
    }
    let joined = parts.join("\n\n");
    if joined.len() <= MAX_TRANSCRIPT_CHARS {
        return joined;
    }
    let mut end = MAX_TRANSCRIPT_CHARS;
    while !joined.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    format!("{}\n...[earlier transcript clipped]", &joined[..end])
}

#[derive(Debug, Deserialize)]
pub struct BudgetQuery {
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ContextBudgetResponse {
    pub model: Option<String>,
    pub model_context_limit: Option<u32>,
    pub model_loaded: bool,
    pub model_memory_bytes: Option<u64>,
    pub adaptive_context_budget: Option<u64>,
    pub pressure_level: &'static str,
    pub is_small_gpu: bool,
    pub vram_total_bytes: Option<u64>,
    pub vram_used_bytes: Option<u64>,
    pub vram_free_bytes: Option<u64>,
    pub vram_safety_margin_bytes: u64,
    pub kv_bytes_per_token: u64,
    pub ram_total_bytes: Option<u64>,
    pub ram_available_bytes: Option<u64>,
    pub ram_pressure: bool,
    pub active_requests: usize,
    pub active_workflows: usize,
    pub note: Option<String>,
}

pub async fn context_budget(
    State(state): State<GatewayState>,
    Query(query): Query<BudgetQuery>,
) -> Json<ContextBudgetResponse> {
    let requested = query
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("(auto"));

    let (model_id, model_ctx, model_loaded, model_mem, target_node) = {
        let reg_lock = state.swarm.registry();
        let reg = reg_lock.read().unwrap();
        let entry = requested
            .and_then(|id| reg.get(id))
            .or_else(|| reg.all().into_iter().find(|m| m.load_state == LoadState::Loaded))
            .or_else(|| reg.all().into_iter().next());
        match entry {
            Some(m) => (
                Some(m.id.clone()),
                m.context_window,
                m.load_state == LoadState::Loaded,
                m.memory_requirement_bytes,
                m.host_node.unwrap_or_else(|| state.swarm.identity()),
            ),
            None => (
                requested.map(str::to_string),
                None,
                false,
                None,
                state.swarm.identity(),
            ),
        }
    };

    let node_info = state.swarm.node_info(&target_node);
    let (vram_total, vram_used, vram_free) = match node_info.as_ref().and_then(|n| n.hardware.as_ref()) {
        Some(hw) => {
            if let Some(gpu) = hw.gpus.iter().max_by_key(|g| g.vram_total_bytes.unwrap_or(0)) {
                let free = match (gpu.vram_total_bytes, gpu.vram_used_bytes) {
                    (Some(t), Some(u)) => Some(t.saturating_sub(u)),
                    _ => None,
                };
                (gpu.vram_total_bytes, gpu.vram_used_bytes, free)
            } else {
                (None, None, None)
            }
        }
        None => (None, None, None),
    };

    let orch_status = state.orchestrator.status_json();
    let active_workflows = orch_status
        .get("active_workflows")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    let ram_total = orch_status
        .pointer("/memory/ram_total")
        .and_then(|v| v.as_u64())
        .or_else(|| {
            node_info
                .as_ref()
                .and_then(|n| n.hardware.as_ref())
                .and_then(|hw| hw.ram_total_bytes)
        });
    let ram_available = orch_status
        .pointer("/memory/ram_available")
        .and_then(|v| v.as_u64())
        .or_else(|| {
            node_info
                .as_ref()
                .and_then(|n| n.hardware.as_ref())
                .and_then(|hw| hw.ram_available_bytes)
        });
    let ram_pressure = orch_status
        .pointer("/memory/pressure")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let safety_margin = state.swarm.config().vram.safety_margin_bytes;
    let kv_bytes_per_token = state.swarm.config().orchestrator.kv_bytes_per_token.max(1);
    let active_requests = state.swarm.vram_broker().total_active_requests();
    let concurrent_agents = active_requests.max(active_workflows).max(1) as u64;

    let is_small_gpu = vram_total.is_some_and(|total| total <= 6_500_000_000);
    let mut note: Option<String> = None;

    let adaptive_context_budget = vram_free.map(|free| {
        let unloaded_weight_cost = if model_loaded {
            0
        } else {
            model_mem.unwrap_or(0)
        };
        let usable = free
            .saturating_sub(safety_margin)
            .saturating_sub(unloaded_weight_cost);
        let raw_tokens = usable / (kv_bytes_per_token.saturating_mul(concurrent_agents));
        let capped = model_ctx
            .map(|limit| raw_tokens.min(u64::from(limit)))
            .unwrap_or(raw_tokens);
        if is_small_gpu {
            note = Some("6 GiB GPU safety thresholds active; compact early to avoid OOM".into());
        }
        capped
    });

    let pressure_level = match (vram_total, vram_free, ram_pressure) {
        (Some(total), Some(free), _) if total > 0 => {
            let used_ratio = total.saturating_sub(free) as f64 / total as f64;
            let small_crit_floor = if is_small_gpu { 512 * 1024 * 1024 } else { safety_margin };
            let small_high_floor = if is_small_gpu { 896 * 1024 * 1024 } else { safety_margin.saturating_mul(2) };
            let small_warn_floor = if is_small_gpu { 1400 * 1024 * 1024 } else { safety_margin.saturating_mul(3) };

            if used_ratio >= 0.92 || free <= small_crit_floor {
                "critical"
            } else if used_ratio >= 0.82 || free <= small_high_floor || ram_pressure {
                "high"
            } else if used_ratio >= 0.70 || free <= small_warn_floor {
                "warning"
            } else {
                "normal"
            }
        }
        (_, _, true) => "high",
        _ => "normal",
    };

    Json(ContextBudgetResponse {
        model: model_id,
        model_context_limit: model_ctx,
        model_loaded,
        model_memory_bytes: model_mem,
        adaptive_context_budget,
        pressure_level,
        is_small_gpu,
        vram_total_bytes: vram_total,
        vram_used_bytes: vram_used,
        vram_free_bytes: vram_free,
        vram_safety_margin_bytes: safety_margin,
        kv_bytes_per_token,
        ram_total_bytes: ram_total,
        ram_available_bytes: ram_available,
        ram_pressure,
        active_requests,
        active_workflows,
        note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_id_rejects_empty_and_traversal() {
        assert!(validate_id("abc-123_def.json").is_ok());
        assert!(validate_id("").is_err());
        assert!(validate_id("..").is_err());
        assert!(validate_id("a/b").is_err());
        assert!(validate_id(&"x".repeat(129)).is_err());
    }

    #[test]
    fn compaction_guard_prevents_overlapping_compactions_and_releases_on_drop() {
        let set = Arc::new(Mutex::new(HashSet::new()));
        let g1 = CompactionGuard::acquire(&set, "conv-1");
        assert!(g1.is_some());
        assert!(CompactionGuard::acquire(&set, "conv-1").is_none());
        assert!(CompactionGuard::acquire(&set, "conv-2").is_some());
        drop(g1);
        assert!(CompactionGuard::acquire(&set, "conv-1").is_some());
    }

    #[test]
    fn compaction_transcript_preserves_prior_summary_and_turns() {
        let msgs = vec![
            StoredMessage {
                role: "user".into(),
                content: "inspect src/lib.rs".into(),
                images: Vec::new(),
                metadata: None,
                created_at: 1,
            },
            StoredMessage {
                role: "assistant".into(),
                content: "found bug in Gate".into(),
                images: Vec::new(),
                metadata: None,
                created_at: 2,
            },
        ];
        let text = build_compaction_transcript(&msgs, Some("earlier decision: keep API"));
        assert!(text.contains("[Prior Summary]"));
        assert!(text.contains("earlier decision: keep API"));
        assert!(text.contains("inspect src/lib.rs"));
        assert!(text.contains("found bug in Gate"));
    }
}
