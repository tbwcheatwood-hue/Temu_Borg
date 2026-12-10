//! Deterministic pre-flight request classification for `model: "auto"`.
//!
//! The scorer runs before the VRAM broker is asked for a slot. It reads only
//! the request body, never the network, so two identical bodies always produce
//! the same tier, model choice, and link penalty. It classifies a request into
//! `light`, `standard`, or `heavy` work and ranks candidate models for that
//! tier. `link_penalty` turns live Tailscale path/jitter/loss readings into a
//! score deduction so a relayed or lossy peer loses to a direct one.

use serde_json::Value;

/// Work class for one inference request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestTier {
    Light,
    Standard,
    Heavy,
}

impl RequestTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Standard => "standard",
            Self::Heavy => "heavy",
        }
    }
}

impl std::fmt::Display for RequestTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Result of the pre-flight pass over one request body.
#[derive(Debug, Clone, PartialEq)]
pub struct PreflightScore {
    pub tier: RequestTier,
    pub score: f32,
    pub estimated_tokens: usize,
    pub code_block_ratio: f32,
    pub tool_calls: usize,
    pub reasons: Vec<String>,
}

/// Hard limit used when a client sends an absurd `max_tokens`. The router
/// still enforces the real model context; this only keeps the arithmetic sane.
const MAX_TOKEN_FLOOR: u64 = 1_000_000;

/// Largest prompt text this pass measures. A body beyond this is already
/// past every tier threshold, so the scan stops instead of copying megabytes.
const MAX_SCANNED_CHARS: usize = 4 * 1024 * 1024;

/// Classify an OpenAI chat-completions JSON body before routing.
///
/// `estimated_tokens` is `chars / 4`, raised to the `max_tokens` /
/// `max_completion_tokens` value when the client sent one: asking for a long
/// completion is a signal about the work, not only the reply.
pub fn classify_request(payload: &Value) -> PreflightScore {
    let mut total_chars = 0usize;
    let mut system_chars = 0usize;
    let mut text = String::new();

    if let Some(messages) = payload.get("messages").and_then(Value::as_array) {
        for message in messages {
            let body = message.get("content").map(content_text).unwrap_or_default();
            let chars = body.chars().count();
            total_chars = total_chars.saturating_add(chars);
            if message
                .get("role")
                .and_then(Value::as_str)
                .is_some_and(|role| role.eq_ignore_ascii_case("system"))
            {
                system_chars = system_chars.saturating_add(chars);
            }
            if text.chars().count() < MAX_SCANNED_CHARS {
                text.push_str(&body);
                text.push('\n');
            }
        }
    }
    // Legacy completion and embeddings clients send a bare `prompt`.
    if let Some(prompt) = payload.get("prompt").and_then(Value::as_str) {
        let chars = prompt.chars().count();
        total_chars = total_chars.saturating_add(chars);
        if text.chars().count() < MAX_SCANNED_CHARS {
            text.push_str(prompt);
        }
    }

    let mut estimated_tokens = total_chars.div_ceil(4);
    let mut reasons: Vec<String> = Vec::new();
    if total_chars > 0 {
        reasons.push(format!("{total_chars} chars -> {estimated_tokens} tokens"));
    }

    let (code_chars, code_blocks, diff_lines) = code_density(&text);
    let code_block_ratio = if total_chars == 0 {
        0.0
    } else {
        let dense = code_chars.saturating_add(diff_lines.saturating_mul(24));
        (dense.min(total_chars) as f32 / total_chars as f32).min(1.0)
    };
    if code_blocks > 0 {
        reasons.push(format!(
            "{code_blocks} code block(s), density {code_block_ratio:.2}"
        ));
    } else if diff_lines > 0 {
        reasons.push(format!("{diff_lines} diff line(s)"));
    }

    let tool_calls = payload
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    if tool_calls > 0 {
        reasons.push(format!("{tool_calls} tool definition(s)"));
    }

    if let Some(floor) = completion_floor(payload)
        && floor > estimated_tokens
    {
        estimated_tokens = floor;
        reasons.push(format!("max_tokens floor {floor}"));
    }

    let system_weight = system_chars as f32 / 8000.0;
    if system_chars >= 1000 {
        reasons.push(format!("system prompt {system_chars} chars"));
    }

    let score = round2(
        estimated_tokens as f32 / 1000.0
            + code_block_ratio * 3.0
            + tool_calls as f32 * 0.5
            + system_weight,
    );
    let tier = if score >= 6.0 || estimated_tokens >= 12_000 || tool_calls >= 8 {
        RequestTier::Heavy
    } else if score <= 1.0 && estimated_tokens <= 600 && tool_calls == 0 {
        RequestTier::Light
    } else {
        RequestTier::Standard
    };
    reasons.push(format!("score {score:.2} -> {}", tier.as_str()));

    PreflightScore {
        tier,
        score,
        estimated_tokens,
        code_block_ratio,
        tool_calls,
        reasons,
    }
}

/// A model the registry can serve, reduced to what the tier ranking needs.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelChoice {
    pub id: String,
    pub memory_bytes: Option<u64>,
    pub context_window: Option<u32>,
    pub loaded: bool,
}

const GIB: u64 = 1024 * 1024 * 1024;

/// Pick one model id for a tier. `None` only when no choice can hold the prompt.
///
/// A model with a known context window must cover the prompt plus a 512-token
/// reserve; a model with no reported window stays eligible. `light` prefers the
/// smallest resident footprint, `heavy` the largest, and `standard` the one
/// closest to 4 GiB. Ties prefer a warm model, then the id, so the result is
/// stable across runs.
pub fn choose_model_for_tier(
    tier: RequestTier,
    estimated_tokens: usize,
    choices: &[ModelChoice],
) -> Option<String> {
    let required = (estimated_tokens as u64).saturating_add(512);
    let mut eligible: Vec<&ModelChoice> = choices
        .iter()
        .filter(|choice| match choice.context_window {
            Some(window) => (window as u64) >= required,
            None => true,
        })
        .collect();
    if eligible.is_empty() {
        return None;
    }
    eligible.sort_by(|a, b| {
        let (ka, kb) = (primary_key(tier, a), primary_key(tier, b));
        match (ka, kb) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
        .then_with(|| b.loaded.cmp(&a.loaded))
        .then_with(|| a.id.cmp(&b.id))
    });
    eligible.first().map(|choice| choice.id.clone())
}

fn primary_key(tier: RequestTier, choice: &ModelChoice) -> Option<i64> {
    let memory = choice.memory_bytes?.min(i64::MAX as u64) as i64;
    Some(match tier {
        RequestTier::Light => memory,
        RequestTier::Heavy => -memory,
        RequestTier::Standard => (memory - 4 * GIB as i64).abs(),
    })
}

/// Score deduction for one peer's live link.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkPenalty {
    /// Points subtracted from a node's scheduler score. Always >= 0.
    pub penalty: f64,
    /// Short human-readable reason, `None` when there is no penalty.
    pub reason: Option<String>,
}

/// Penalize relayed / high-jitter / lossy peers. `interactive` is true for
/// streaming chat requests, where added latency is felt on every token.
pub fn link_penalty(
    path: Option<&str>,
    rtt_ms: Option<f64>,
    jitter_ms: Option<f32>,
    packet_loss_ratio: Option<f32>,
    interactive: bool,
) -> LinkPenalty {
    let mut penalty = 0.0f64;
    let mut factors: Vec<String> = Vec::new();

    match path.map(|raw| raw.trim().to_ascii_lowercase()).as_deref() {
        Some("direct") => {}
        Some("relay") => {
            penalty += if interactive { 8.0 } else { 2.0 };
            factors.push("relay link".to_string());
        }
        _ => {
            penalty += 1.0;
            factors.push("unknown path".to_string());
        }
    }

    let rtt = finite_f64(rtt_ms);
    if let Some(rtt) = rtt
        && (rtt > 40.0 || (interactive && rtt > 150.0))
    {
        penalty += rtt / 50.0;
        factors.push(format!("rtt {rtt:.0}ms"));
    }
    if let Some(jitter) = finite_f32(jitter_ms)
        && jitter > 0.0
    {
        penalty += f64::from(jitter) / 10.0;
        factors.push(format!("jitter {jitter:.0}ms"));
    }
    if let Some(loss) = finite_f32(packet_loss_ratio)
        && loss > 0.0
    {
        penalty += f64::from(loss) * 100.0;
        factors.push(format!("loss {:.1}%", f64::from(loss) * 100.0));
    }

    let penalty = ((penalty.max(0.0) * 1000.0).round()) / 1000.0;
    LinkPenalty {
        penalty,
        reason: (!factors.is_empty()).then(|| factors.join(",")),
    }
}

fn finite_f64(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite() && *v >= 0.0)
}

fn finite_f32(value: Option<f32>) -> Option<f32> {
    value.filter(|v| v.is_finite() && *v >= 0.0)
}

fn round2(value: f32) -> f32 {
    if value.is_finite() {
        (value * 100.0).round() / 100.0
    } else {
        0.0
    }
}

/// `content` is a string, or an array of parts whose `text` is joined.
fn content_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => {
            let mut out = String::new();
            for part in parts {
                let text = part
                    .get("text")
                    .and_then(Value::as_str)
                    .or_else(|| part.as_str());
                let Some(text) = text else { continue };
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
            out
        }
        _ => String::new(),
    }
}

/// `(code chars, fenced blocks, diff lines outside fences)`.
fn code_density(text: &str) -> (usize, usize, usize) {
    let mut code_chars = 0usize;
    let mut blocks = 0usize;
    let mut diff_lines = 0usize;
    let mut in_block = false;
    for line in text.split_inclusive('\n') {
        if line.contains("```") {
            in_block = !in_block;
            if in_block {
                blocks += 1;
            }
            continue;
        }
        if in_block {
            code_chars = code_chars.saturating_add(line.chars().count());
        } else {
            let trimmed = line.trim_start();
            let diff = (trimmed.starts_with('+') && !trimmed.starts_with("+++"))
                || (trimmed.starts_with('-') && !trimmed.starts_with("---"));
            if diff {
                diff_lines += 1;
            }
        }
    }
    (code_chars, blocks, diff_lines)
}

fn completion_floor(payload: &Value) -> Option<usize> {
    for key in ["max_completion_tokens", "max_tokens"] {
        let Some(value) = payload.get(key) else {
            continue;
        };
        let raw = value
            .as_u64()
            .or_else(|| value.as_i64().and_then(|n| u64::try_from(n).ok()))?;
        if raw > 0 {
            return Some(raw.min(MAX_TOKEN_FLOOR) as usize);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chat(content: Value) -> Value {
        json!({
            "model": "auto",
            "messages": [{"role": "user", "content": content}],
        })
    }

    #[test]
    fn a_tiny_chat_is_light() {
        let score = classify_request(&chat(json!("hi")));
        assert_eq!(score.tier, RequestTier::Light);
        assert_eq!(score.tool_calls, 0);
        assert!(score.estimated_tokens <= 2, "{}", score.estimated_tokens);
        assert_eq!(score.code_block_ratio, 0.0);
        assert_eq!(
            score.reasons.last().map(String::as_str),
            Some("score 0.00 -> light")
        );
    }

    #[test]
    fn a_long_code_block_is_heavy() {
        let code = "fn main() { println!(\"hello\"); }\n".repeat(700);
        let score = classify_request(&chat(json!(format!("```rust\n{code}```"))));
        assert_eq!(score.tier, RequestTier::Heavy);
        assert!(score.code_block_ratio > 0.9, "{}", score.code_block_ratio);
        assert!(score.score >= 6.0, "{}", score.score);
    }

    #[test]
    fn eight_tool_definitions_force_heavy() {
        let tools: Vec<Value> = (0..8)
            .map(|i| json!({"type": "function", "function": {"name": format!("t{i}")}}))
            .collect();
        let score = classify_request(&json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "run"}],
            "tools": tools,
        }));
        assert_eq!(score.tool_calls, 8);
        assert_eq!(score.tier, RequestTier::Heavy);
    }

    #[test]
    fn a_three_thousand_token_prompt_is_standard() {
        let text = "word ".repeat(2400); // 12_000 chars -> 3_000 tokens
        let score = classify_request(&chat(json!(text)));
        assert_eq!(score.estimated_tokens, 3000);
        assert_eq!(score.tier, RequestTier::Standard);
        assert_eq!(score.reasons.len(), 2, "{:?}", score.reasons);
    }

    #[test]
    fn twelve_thousand_tokens_is_heavy() {
        let score = classify_request(&chat(json!("a".repeat(48_000))));
        assert_eq!(score.estimated_tokens, 12_000);
        assert_eq!(score.tier, RequestTier::Heavy);
    }

    #[test]
    fn an_empty_body_is_light_without_panicking() {
        let score = classify_request(&json!({}));
        assert_eq!(score.tier, RequestTier::Light);
        assert_eq!(score.score, 0.0);
        assert_eq!(score.estimated_tokens, 0);
        assert_eq!(score.tool_calls, 0);
        assert_eq!(score.reasons, vec!["score 0.00 -> light".to_string()]);
    }

    #[test]
    fn array_content_parts_are_counted() {
        let payload = json!({
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "x".repeat(4000)},
                    {"type": "image_url", "image_url": {"url": "data:,"}}
                ]
            }]
        });
        let score = classify_request(&payload);
        assert_eq!(score.estimated_tokens, 1000);
        assert_eq!(score.tier, RequestTier::Standard);
    }

    #[test]
    fn max_tokens_raises_the_estimate_and_a_system_prompt_is_reported() {
        let payload = json!({
            "messages": [
                {"role": "system", "content": "s".repeat(2000)},
                {"role": "user", "content": "hi"}
            ],
            "max_completion_tokens": 9000,
        });
        let score = classify_request(&payload);
        assert_eq!(score.estimated_tokens, 9000);
        assert_eq!(score.tier, RequestTier::Heavy);
        assert!(
            score
                .reasons
                .iter()
                .any(|r| r.contains("system prompt 2000 chars"))
        );
        assert!(
            score
                .reasons
                .iter()
                .any(|r| r.contains("max_tokens floor 9000"))
        );
    }

    fn choices() -> Vec<ModelChoice> {
        vec![
            ModelChoice {
                id: "small".into(),
                memory_bytes: Some(2 * GIB),
                context_window: Some(4096),
                loaded: false,
            },
            ModelChoice {
                id: "mid".into(),
                memory_bytes: Some(4 * GIB),
                context_window: Some(32768),
                loaded: false,
            },
            ModelChoice {
                id: "big".into(),
                memory_bytes: Some(20 * GIB),
                context_window: Some(131072),
                loaded: false,
            },
        ]
    }

    #[test]
    fn light_picks_the_smallest_and_heavy_the_largest() {
        let all = choices();
        assert_eq!(
            choose_model_for_tier(RequestTier::Light, 100, &all).as_deref(),
            Some("small")
        );
        assert_eq!(
            choose_model_for_tier(RequestTier::Heavy, 4000, &all).as_deref(),
            Some("big")
        );
        assert_eq!(
            choose_model_for_tier(RequestTier::Standard, 1000, &all).as_deref(),
            Some("mid")
        );
    }

    #[test]
    fn a_model_whose_context_cannot_hold_the_prompt_is_excluded() {
        let all = choices();
        // 12_000 tokens needs 12_512; the 4k model is out, the 32k one wins.
        assert_eq!(
            choose_model_for_tier(RequestTier::Light, 12_000, &all).as_deref(),
            Some("mid")
        );
        assert_eq!(
            choose_model_for_tier(RequestTier::Heavy, 200_000, &all),
            None
        );
        assert_eq!(choose_model_for_tier(RequestTier::Heavy, 0, &[]), None);
    }

    #[test]
    fn a_warm_model_wins_a_memory_tie_and_ids_break_the_rest() {
        let all = vec![
            ModelChoice {
                id: "b".into(),
                memory_bytes: Some(4 * GIB),
                context_window: None,
                loaded: false,
            },
            ModelChoice {
                id: "a".into(),
                memory_bytes: Some(4 * GIB),
                context_window: None,
                loaded: true,
            },
            ModelChoice {
                id: "unknown-size".into(),
                memory_bytes: None,
                context_window: None,
                loaded: true,
            },
        ];
        assert_eq!(
            choose_model_for_tier(RequestTier::Standard, 10, &all).as_deref(),
            Some("a")
        );
        // The known 4 GiB model sorts ahead of the unknown-size one.
        assert_eq!(
            choose_model_for_tier(RequestTier::Light, 10, &all).as_deref(),
            Some("a")
        );
    }

    #[test]
    fn a_direct_low_latency_link_has_no_penalty() {
        let penalty = link_penalty(Some("direct"), Some(12.0), None, Some(0.0), true);
        assert_eq!(penalty.penalty, 0.0);
        assert!(penalty.reason.is_none());
    }

    #[test]
    fn a_relay_penalizes_streaming_more_than_batch_work() {
        let interactive = link_penalty(Some("relay"), None, None, None, true);
        let batch = link_penalty(Some("relay"), None, None, None, false);
        assert_eq!(interactive.penalty, 8.0);
        assert_eq!(batch.penalty, 2.0);
        assert!(interactive.penalty > batch.penalty);
        assert_eq!(interactive.reason.as_deref(), Some("relay link"));
        // A relayed peer loses to a direct one even when the direct peer is slower.
        let direct = link_penalty(Some("direct"), Some(90.0), None, None, true);
        assert!(direct.penalty < interactive.penalty);
    }

    #[test]
    fn jitter_and_loss_raise_the_penalty_with_a_reason() {
        let clean = link_penalty(Some("Direct"), Some(10.0), None, None, false);
        let jitter = link_penalty(Some("Direct"), Some(10.0), Some(40.0), None, false);
        let lossy = link_penalty(Some("Direct"), Some(10.0), None, Some(0.05), false);
        assert_eq!(clean.penalty, 0.0);
        assert_eq!(jitter.penalty, 4.0);
        assert_eq!(lossy.penalty, 5.0);
        assert_eq!(jitter.reason.as_deref(), Some("jitter 40ms"));
        assert_eq!(lossy.reason.as_deref(), Some("loss 5.0%"));
    }

    #[test]
    fn a_slow_direct_link_and_an_unknown_path_are_penalized() {
        let slow = link_penalty(Some("direct"), Some(220.0), None, None, true);
        assert_eq!(slow.penalty, 4.4);
        assert_eq!(slow.reason.as_deref(), Some("rtt 220ms"));
        let unknown = link_penalty(None, None, None, None, false);
        assert_eq!(unknown.penalty, 1.0);
        assert_eq!(unknown.reason.as_deref(), Some("unknown path"));
    }

    #[test]
    fn non_finite_metrics_never_produce_a_penalty() {
        let penalty = link_penalty(
            Some("direct"),
            Some(f64::NAN),
            Some(f32::INFINITY),
            Some(f32::NAN),
            true,
        );
        assert_eq!(penalty.penalty, 0.0);
        assert!(penalty.reason.is_none());
        let negative = link_penalty(Some("direct"), Some(-5.0), Some(-1.0), Some(-0.2), true);
        assert_eq!(negative.penalty, 0.0);
    }
}
