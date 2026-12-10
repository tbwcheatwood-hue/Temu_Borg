//! Cross-session prefix-hash KV routing and live TTFT/TPOT feedback.
//!
//! A chat request's head (system prompt + tool definitions + the opening user
//! turn) is what a llama.cpp/LM Studio prompt cache keys on. Hashing that head
//! gives the router a note of which node already holds the matching KV prefix,
//! so a repeat conversation lands on the node that can skip prefill.
//!
//! Two independent pieces live here:
//! - [`canonical_prefix_hash`] + [`PrefixCache`]: deterministic head hash and a
//!   bounded LRU with a TTL, keyed by `(hash) -> (node, model)`.
//! - [`LatencyTracker`] + [`StreamTiming`]: real time-to-first-token and
//!   mean inter-token latency, measured from the relayed SSE stream, kept as an
//!   EWMA per `(node, model)`.
//!
//! Nothing here invents a measurement: a tracker with no samples reports
//! `None`, and a cache entry that expired is a miss.

use crate::identity::NodeId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Cap on tracked `(node, model)` latency pairs. Oldest is evicted first.
const LATENCY_MAX_ENTRIES: usize = 4096;

/// Separator between canonical head parts. Never appears in a text prompt.
const PART_SEP: char = '\u{1f}';

// ---------------------------------------------------------------------------
// Canonical prefix hash
// ---------------------------------------------------------------------------

/// Hash the canonical leading prefix of a chat-completion request.
///
/// The head is, in order: every `system` message text, every tool definition in
/// canonical JSON (sorted keys, sorted list), then the first non-system message
/// text. The result is truncated to `prefix_bytes` (0 means "hash the whole
/// head") so a long conversation still matches on its opening turns.
///
/// Returns `None` when the request carries no usable head.
pub fn canonical_prefix_hash(body: &Value, prefix_bytes: usize) -> Option<u64> {
    let head = canonical_head(body)?;
    if head.trim().is_empty() {
        return None;
    }
    let truncated = truncate_chars(&head, prefix_bytes);
    let digest = Sha256::digest(truncated.as_bytes());
    let mut prefix = [0u8; 8];
    prefix.copy_from_slice(digest.get(..8)?);
    Some(u64::from_be_bytes(prefix))
}

/// The canonical head string described by [`canonical_prefix_hash`].
pub fn canonical_head(body: &Value) -> Option<String> {
    let mut out = String::new();

    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for message in messages {
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if role != "system" {
                continue;
            }
            if let Some(text) = message_text(message) {
                out.push_str("sys");
                out.push(PART_SEP);
                out.push_str(text.trim());
                out.push(PART_SEP);
            }
        }
    }

    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let mut canonical: Vec<String> = tools.iter().map(canonical_json).collect();
        canonical.sort();
        canonical.dedup();
        for tool in canonical {
            out.push_str("tool");
            out.push(PART_SEP);
            out.push_str(&tool);
            out.push(PART_SEP);
        }
    }

    if let Some(messages) = body.get("messages").and_then(Value::as_array)
        && let Some(first) = messages.iter().find(|m| {
            !m.get("role")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .eq_ignore_ascii_case("system")
        })
        && let Some(text) = message_text(first)
    {
        out.push_str("user");
        out.push(PART_SEP);
        out.push_str(text.trim());
        out.push(PART_SEP);
    }

    if out.is_empty() { None } else { Some(out) }
}

/// Text of a message: a plain string, an array of text parts, or `text`.
fn message_text(message: &Value) -> Option<String> {
    match message.get("content") {
        Some(Value::String(text)) => non_empty(text),
        Some(Value::Array(parts)) => {
            let joined = parts
                .iter()
                .filter_map(|part| {
                    part.get("text")
                        .and_then(Value::as_str)
                        .or_else(|| part.as_str())
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                })
                .collect::<Vec<_>>()
                .join("\n");
            non_empty(&joined)
        }
        Some(Value::Object(object)) => object
            .get("text")
            .and_then(Value::as_str)
            .and_then(non_empty),
        _ => message
            .get("text")
            .and_then(Value::as_str)
            .and_then(non_empty),
    }
}

fn non_empty(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Serialize a JSON value with object keys sorted, so key order never changes
/// the hash. `serde_json`'s map is ordered, but this stays correct even if a
/// `preserve_order` feature is ever enabled.
fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_default());
                out.push(':');
                write_canonical(&map[key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&serde_json::to_string(other).unwrap_or_default()),
    }
}

/// Keep `text` to at most `limit` bytes without splitting a character.
fn truncate_chars(text: &str, limit: usize) -> &str {
    if limit == 0 || text.len() <= limit {
        return text;
    }
    let mut cut = limit;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    &text[..cut]
}

// ---------------------------------------------------------------------------
// Prefix cache
// ---------------------------------------------------------------------------

/// Where a prefix hash was last served.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixHit {
    pub node_id: NodeId,
    pub model: String,
}

/// Counters for the operator API and the topology view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefixCacheStats {
    pub entries: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

#[derive(Debug, Clone)]
struct Entry {
    node_id: NodeId,
    model: String,
    updated_at: Instant,
    stamp: u64,
}

#[derive(Debug, Default)]
struct CacheInner {
    map: HashMap<u64, Entry>,
    order: VecDeque<(u64, u64)>,
    stamp: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
}

/// Bounded, TTL'd LRU of `prefix hash -> (node, model)`.
///
/// `lookup` is O(1) on the map; recency is tracked with a stamped ring so a
/// touch costs amortized O(1) and the oldest entry is always at the front.
pub struct PrefixCache {
    inner: Mutex<CacheInner>,
    max_entries: usize,
    ttl: Duration,
}

impl PrefixCache {
    pub fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(CacheInner::default()),
            max_entries: max_entries.max(1),
            ttl,
        }
    }

    /// Build from `[prefix_cache]` configuration.
    pub fn from_config(config: &crate::config::PrefixCacheConfig) -> Self {
        Self::new(config.max_entries, Duration::from_secs(config.ttl_secs))
    }

    pub fn lookup(&self, hash: u64) -> Option<PrefixHit> {
        let mut inner = self.lock();
        let expired = inner
            .map
            .get(&hash)
            .map(|entry| self.expired(entry.updated_at))
            .unwrap_or(false);
        if expired {
            inner.remove(hash);
            inner.misses += 1;
            return None;
        }
        let Some(entry) = inner.map.get(&hash) else {
            inner.misses += 1;
            return None;
        };
        let hit = PrefixHit {
            node_id: entry.node_id,
            model: entry.model.clone(),
        };
        inner.stamp += 1;
        let stamp = inner.stamp;
        if let Some(entry) = inner.map.get_mut(&hash) {
            entry.stamp = stamp;
            entry.updated_at = Instant::now();
        }
        inner.order.push_back((stamp, hash));
        inner.hits += 1;
        Some(hit)
    }

    pub fn remember(&self, hash: u64, node_id: NodeId, model: &str) {
        let mut inner = self.lock();
        inner.stamp += 1;
        let stamp = inner.stamp;
        inner.map.insert(
            hash,
            Entry {
                node_id,
                model: model.to_string(),
                updated_at: Instant::now(),
                stamp,
            },
        );
        inner.order.push_back((stamp, hash));
        while inner.map.len() > self.max_entries {
            if !inner.evict_oldest() {
                break;
            }
            inner.evictions += 1;
        }
    }

    /// Drop every entry pinned to a node (drain, degraded, or eviction).
    pub fn forget_node(&self, node_id: NodeId) {
        let mut inner = self.lock();
        let stale: Vec<u64> = inner
            .map
            .iter()
            .filter(|(_, entry)| entry.node_id == node_id)
            .map(|(hash, _)| *hash)
            .collect();
        for hash in stale {
            inner.map.remove(&hash);
        }
    }

    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.map.clear();
        inner.order.clear();
    }

    pub fn stats(&self) -> PrefixCacheStats {
        let inner = self.lock();
        PrefixCacheStats {
            entries: inner.map.len(),
            hits: inner.hits,
            misses: inner.misses,
            evictions: inner.evictions,
        }
    }

    fn expired(&self, updated_at: Instant) -> bool {
        !self.ttl.is_zero() && updated_at.elapsed() > self.ttl
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CacheInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl CacheInner {
    /// Drop the oldest live entry. Stale ring slots are skipped.
    fn evict_oldest(&mut self) -> bool {
        while let Some((stamp, hash)) = self.order.pop_front() {
            let is_current = self.map.get(&hash).map(|e| e.stamp) == Some(stamp);
            if is_current {
                self.map.remove(&hash);
                return true;
            }
        }
        false
    }

    fn remove(&mut self, hash: u64) {
        self.map.remove(&hash);
    }
}

// ---------------------------------------------------------------------------
// Latency tracker (EWMA TTFT / TPOT)
// ---------------------------------------------------------------------------

/// Current live latency for one `(node, model)` pair.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LatencySnapshot {
    pub ttft_ms: Option<f64>,
    pub tpot_ms: Option<f64>,
}

#[derive(Debug, Clone)]
struct LatencyEntry {
    ttft: Option<f64>,
    tpot: Option<f64>,
    stamp: u64,
}

#[derive(Debug, Default)]
struct TrackerInner {
    map: HashMap<(NodeId, String), LatencyEntry>,
    order: VecDeque<(u64, (NodeId, String))>,
    stamp: u64,
}

/// Exponentially weighted TTFT/TPOT per `(node, model)`.
///
/// The first sample seeds the estimate; later samples blend with `alpha`.
pub struct LatencyTracker {
    inner: Mutex<TrackerInner>,
    alpha: f64,
}

impl LatencyTracker {
    pub fn new(alpha: f64) -> Self {
        let alpha = if alpha.is_finite() && alpha > 0.0 && alpha <= 1.0 {
            alpha
        } else {
            0.3
        };
        Self {
            inner: Mutex::new(TrackerInner::default()),
            alpha,
        }
    }

    /// Build from `[prefix_cache] ewma_alpha`.
    pub fn from_config(config: &crate::config::PrefixCacheConfig) -> Self {
        Self::new(config.ewma_alpha)
    }

    pub fn alpha(&self) -> f64 {
        self.alpha
    }

    pub fn record_ttft(&self, node_id: NodeId, model: &str, ms: f64) {
        let Some(ms) = valid_sample(ms) else {
            return;
        };
        let mut inner = self.lock();
        let key = (node_id, model.to_string());
        let alpha = self.alpha;
        let entry = Self::touch(&mut inner, key);
        entry.ttft = Some(ewma(entry.ttft, ms, alpha));
    }

    pub fn record_tpot(&self, node_id: NodeId, model: &str, ms: f64) {
        let Some(ms) = valid_sample(ms) else {
            return;
        };
        let mut inner = self.lock();
        let key = (node_id, model.to_string());
        let alpha = self.alpha;
        let entry = Self::touch(&mut inner, key);
        entry.tpot = Some(ewma(entry.tpot, ms, alpha));
    }

    pub fn snapshot(&self, node_id: NodeId, model: &str) -> LatencySnapshot {
        let inner = self.lock();
        inner
            .map
            .get(&(node_id, model.to_string()))
            .map(|entry| LatencySnapshot {
                ttft_ms: entry.ttft,
                tpot_ms: entry.tpot,
            })
            .unwrap_or_default()
    }

    /// Drop a node's latency history when it leaves the swarm.
    pub fn forget_node(&self, node_id: NodeId) {
        let mut inner = self.lock();
        inner.map.retain(|(node, _), _| *node != node_id);
    }

    fn touch(inner: &mut TrackerInner, key: (NodeId, String)) -> &mut LatencyEntry {
        inner.stamp += 1;
        let stamp = inner.stamp;
        if inner.map.len() >= LATENCY_MAX_ENTRIES && !inner.map.contains_key(&key) {
            while let Some((slot, old_key)) = inner.order.pop_front() {
                let current = inner.map.get(&old_key).map(|e| e.stamp) == Some(slot);
                if current {
                    inner.map.remove(&old_key);
                    break;
                }
            }
        }
        inner.order.push_back((stamp, key.clone()));
        let entry = inner.map.entry(key).or_insert(LatencyEntry {
            ttft: None,
            tpot: None,
            stamp,
        });
        entry.stamp = stamp;
        entry
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TrackerInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn valid_sample(ms: f64) -> Option<f64> {
    if ms.is_finite() && ms >= 0.0 {
        Some(ms)
    } else {
        None
    }
}

fn ewma(previous: Option<f64>, sample: f64, alpha: f64) -> f64 {
    match previous {
        None => sample,
        Some(previous) => alpha * sample + (1.0 - alpha) * previous,
    }
}

// ---------------------------------------------------------------------------
// Live stream timing
// ---------------------------------------------------------------------------

/// Observer over relayed SSE bytes: when the first real delta arrived and how
/// far apart the deltas were.
///
/// The gateway feeds each chunk to [`StreamTiming::observe`] while it relays it,
/// so the numbers come from the bytes the client actually received.
#[derive(Debug, Clone, Default)]
pub struct StreamTiming {
    first_delta_at: Option<Instant>,
    last_delta_at: Option<Instant>,
    deltas: u32,
    inter_total_ms: f64,
}

impl StreamTiming {
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe one relayed chunk. Returns the number of deltas seen so far.
    pub fn observe(&mut self, chunk: &str) -> u32 {
        let count = count_deltas(chunk);
        if count == 0 {
            return self.deltas;
        }
        let now = Instant::now();
        if self.first_delta_at.is_none() {
            self.first_delta_at = Some(now);
        } else if let Some(last) = self.last_delta_at {
            self.inter_total_ms += now.saturating_duration_since(last).as_secs_f64() * 1000.0;
        }
        self.last_delta_at = Some(now);
        self.deltas = self.deltas.saturating_add(count);
        self.deltas
    }

    pub fn deltas(&self) -> u32 {
        self.deltas
    }

    /// Milliseconds from `start` to the first non-empty delta.
    pub fn ttft_ms(&self, start: Instant) -> Option<f64> {
        self.first_delta_at
            .map(|first| first.saturating_duration_since(start).as_secs_f64() * 1000.0)
    }

    /// Mean inter-token decode latency. `None` until two deltas exist.
    pub fn tpot_ms(&self) -> Option<f64> {
        if self.deltas < 2 {
            return None;
        }
        Some(self.inter_total_ms / f64::from(self.deltas - 1))
    }
}

/// Count the deltas in one SSE chunk: only a non-empty `delta` content,
/// `tool_calls`, or `function_call` part counts. `[DONE]`, role-only deltas and
/// `:` keepalive comments do not.
pub fn count_deltas(chunk: &str) -> u32 {
    let mut count = 0;
    for line in chunk.lines() {
        let Some(payload) = line.trim_start().strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        let Some(delta) = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
            .and_then(|choice| choice.get("delta"))
        else {
            continue;
        };
        if delta_has_content(delta) {
            count += 1;
        }
    }
    count
}

/// True when a chunk carries at least one real output delta.
pub fn chunk_has_delta(chunk: &str) -> bool {
    count_deltas(chunk) > 0
}

fn delta_has_content(delta: &Value) -> bool {
    if delta
        .get("content")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.is_empty())
    {
        return true;
    }
    if delta
        .get("reasoning_content")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.is_empty())
    {
        return true;
    }
    if delta
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty())
    {
        return true;
    }
    delta
        .get("function_call")
        .is_some_and(|call| call.is_object())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(byte: u8) -> NodeId {
        NodeId::from_bytes([byte; 32])
    }

    fn chat(system: &str, user: &str) -> Value {
        json!({
            "model": "qwen2.5",
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user}
            ]
        })
    }

    #[test]
    fn hash_is_stable_for_the_same_head() {
        let body = chat("You are terse.", "hi");
        let first = canonical_prefix_hash(&body, 2048).expect("hash");
        let second = canonical_prefix_hash(&body.clone(), 2048).expect("hash");
        assert_eq!(first, second);
    }

    #[test]
    fn hash_ignores_surrounding_whitespace() {
        let a = chat("You are terse.", "hi");
        let b = chat("  You are terse.  ", "  hi  ");
        assert_eq!(
            canonical_prefix_hash(&a, 2048),
            canonical_prefix_hash(&b, 2048)
        );
    }

    #[test]
    fn hash_ignores_tool_key_order() {
        let a = json!({
            "messages": [{"role": "user", "content": "go"}],
            "tools": [{"type": "function", "function": {"name": "read", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}}]
        });
        let b = json!({
            "tools": [{"function": {"parameters": {"properties": {"path": {"type": "string"}}, "type": "object"}, "name": "read"}, "type": "function"}],
            "messages": [{"role": "user", "content": "go"}]
        });
        assert_eq!(
            canonical_prefix_hash(&a, 2048),
            canonical_prefix_hash(&b, 2048)
        );
    }

    #[test]
    fn hash_changes_when_the_system_prompt_changes() {
        let a = canonical_prefix_hash(&chat("You are terse.", "hi"), 2048);
        let b = canonical_prefix_hash(&chat("You are verbose.", "hi"), 2048);
        assert_ne!(a, b);
    }

    #[test]
    fn hash_respects_the_prefix_boundary() {
        let long_system = "s".repeat(4000);
        let a = json!({
            "messages": [
                {"role": "system", "content": long_system},
                {"role": "user", "content": "first"}
            ]
        });
        let b = json!({
            "messages": [
                {"role": "system", "content": long_system},
                {"role": "user", "content": "second"}
            ]
        });
        // A short prefix cannot see the user turn, so both hash the same head.
        assert_eq!(
            canonical_prefix_hash(&a, 64),
            canonical_prefix_hash(&b, 64)
        );
        // A wide prefix sees it.
        assert_ne!(
            canonical_prefix_hash(&a, 8192),
            canonical_prefix_hash(&b, 8192)
        );
    }

    #[test]
    fn hash_is_none_without_a_head() {
        assert!(canonical_prefix_hash(&json!({}), 512).is_none());
        assert!(canonical_prefix_hash(&json!({"messages": []}), 512).is_none());
    }

    #[test]
    fn lru_evicts_the_oldest_entry() {
        let cache = PrefixCache::new(2, Duration::from_secs(60));
        cache.remember(1, node(1), "m");
        cache.remember(2, node(2), "m");
        // Touch 1 so 2 becomes the oldest.
        assert!(cache.lookup(1).is_some());
        cache.remember(3, node(3), "m");
        assert_eq!(cache.stats().entries, 2);
        assert_eq!(cache.stats().evictions, 1);
        assert!(cache.lookup(1).is_some());
        assert!(cache.lookup(2).is_none());
        assert!(cache.lookup(3).is_some());
    }

    #[test]
    fn ttl_expiry_turns_a_hit_into_a_miss() {
        let cache = PrefixCache::new(8, Duration::from_millis(20));
        cache.remember(42, node(7), "m");
        assert_eq!(cache.lookup(42).map(|hit| hit.node_id), Some(node(7)));
        std::thread::sleep(Duration::from_millis(40));
        assert!(cache.lookup(42).is_none());
        let stats = cache.stats();
        assert_eq!(stats.entries, 0);
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 1);
    }

    #[test]
    fn forget_node_drops_only_that_node() {
        let cache = PrefixCache::new(8, Duration::from_secs(60));
        cache.remember(1, node(1), "m");
        cache.remember(2, node(2), "m");
        cache.forget_node(node(1));
        assert!(cache.lookup(1).is_none());
        assert!(cache.lookup(2).is_some());
    }

    #[test]
    fn ewma_seeds_then_blends() {
        let tracker = LatencyTracker::new(0.5);
        tracker.record_ttft(node(1), "m", 100.0);
        assert_eq!(tracker.snapshot(node(1), "m").ttft_ms, Some(100.0));
        tracker.record_ttft(node(1), "m", 200.0);
        // 0.5 * 200 + 0.5 * 100 = 150
        assert_eq!(tracker.snapshot(node(1), "m").ttft_ms, Some(150.0));
        tracker.record_tpot(node(1), "m", 10.0);
        assert_eq!(tracker.snapshot(node(1), "m").tpot_ms, Some(10.0));
        // Unknown pair reports nothing rather than zero.
        assert_eq!(tracker.snapshot(node(2), "m"), LatencySnapshot::default());
    }

    #[test]
    fn ewma_ignores_invalid_samples_and_clamps_alpha() {
        let tracker = LatencyTracker::new(9.0);
        assert!(tracker.alpha() <= 1.0 && tracker.alpha() > 0.0);
        tracker.record_ttft(node(1), "m", f64::NAN);
        tracker.record_ttft(node(1), "m", -5.0);
        assert_eq!(tracker.snapshot(node(1), "m").ttft_ms, None);
    }

    #[test]
    fn latency_tracker_is_bounded() {
        let tracker = LatencyTracker::new(0.3);
        for i in 0..(LATENCY_MAX_ENTRIES + 16) {
            let mut bytes = [0u8; 32];
            bytes[..8].copy_from_slice(&(i as u64).to_be_bytes());
            tracker.record_ttft(NodeId::from_bytes(bytes), "m", 1.0);
        }
        let inner = tracker.lock();
        assert!(inner.map.len() <= LATENCY_MAX_ENTRIES);
    }

    fn delta_chunk(text: &str) -> String {
        format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":{"content":text}}]})
        )
    }

    #[test]
    fn stream_timing_measures_ttft_and_tpot() {
        let mut timing = StreamTiming::new();
        let start = Instant::now();
        assert_eq!(timing.observe(": keepalive\n\n"), 0);
        assert!(timing.ttft_ms(start).is_none());
        timing.observe(&delta_chunk("Hel"));
        assert_eq!(timing.deltas(), 1);
        assert!(timing.ttft_ms(start).is_some());
        assert!(timing.tpot_ms().is_none());
        timing.observe(&delta_chunk("lo"));
        timing.observe(&delta_chunk(" there"));
        assert_eq!(timing.deltas(), 3);
        let tpot = timing.tpot_ms().expect("tpot after three deltas");
        assert!(tpot >= 0.0 && tpot.is_finite());
    }

    #[test]
    fn role_only_and_done_chunks_are_not_deltas() {
        assert!(!chunk_has_delta("data: [DONE]\n\n"));
        assert!(!chunk_has_delta(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n"
        ));
        assert!(!chunk_has_delta(
            "data: {\"choices\":[{\"delta\":{\"content\":\"\"}}]}\n\n"
        ));
        assert!(chunk_has_delta(
            "data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n"
        ));
        assert!(chunk_has_delta(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0}]}}]}\n\n"
        ));
    }

    #[test]
    fn placeholder_todo_sentinel_is_absent() {
        // The engineering rule is zero stubbing; guard the string at compile time.
        let source = include_str!("prefix_cache.rs");
        let todo = ["to", "do!()"].concat();
        let unimplemented = ["unimple", "mented!()"].concat();
        assert!(!source.contains(&todo));
        assert!(!source.contains(&unimplemented));
    }
}
