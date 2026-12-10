//! W3C `traceparent` propagation and the SQLite span store.
//!
//! The gateway accepts an inbound `traceparent` header (or generates a
//! compliant root), makes a child context for its own work, and propagates it
//! to peer `:8080` hops and MCP `_meta.traceparent`. Every stage records one
//! span so the console can draw a real waterfall instead of a guess.
//!
//! Spans live in local SQLite (WAL, same file as the rest of the store) and are
//! pruned by count and by TTL, so the store cannot grow without a bound.

use crate::config::TraceConfig;
use crate::store::Store;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Span names the gateway and the pipeline record.
pub const SPAN_AUTO_CLASSIFY: &str = "auto_classify";
pub const SPAN_PREFIX_LOOKUP: &str = "prefix_lookup";
pub const SPAN_TAILSCALE_PROXY: &str = "tailscale_proxy";
pub const SPAN_LLM_TTFT: &str = "llm_ttft";
pub const SPAN_LLM_DECODE: &str = "llm_decode";
pub const SPAN_MCP_EXEC: &str = "mcp_exec";
pub const SPAN_PIPELINE_STAGE: &str = "pipeline_stage";
pub const SPAN_CRITIC_LOOP: &str = "critic_loop";
pub const SPAN_MEMORY_SYNC: &str = "memory_sync";

/// Flag byte for a sampled root, as W3C defines it.
const TRACEPARENT_FLAGS: &str = "01";

/// Lowercase hex trace id is 16 bytes; span id is 8 bytes.
const TRACE_ID_HEX_LEN: usize = 32;
const SPAN_ID_HEX_LEN: usize = 16;

fn random_hex<const N: usize>() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; N];
    rand::thread_rng().fill_bytes(&mut bytes);
    // A zero id is invalid in W3C, so force one bit on.
    bytes[0] |= 0x01;
    hex::encode(bytes)
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Split a `traceparent` value into `(trace_id, span_id)`.
///
/// Rejects a malformed header, an all-zero id, and the reserved version `ff`.
pub fn parse_traceparent(value: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = value.trim().split('-').collect();
    if parts.len() != 4 {
        return None;
    }
    let (version, trace_id, span_id, flags) = (parts[0], parts[1], parts[2], parts[3]);
    if !is_lower_hex(version, 2) || version == "ff" {
        return None;
    }
    if !is_lower_hex(trace_id, TRACE_ID_HEX_LEN) || trace_id.bytes().all(|b| b == b'0') {
        return None;
    }
    if !is_lower_hex(span_id, SPAN_ID_HEX_LEN) || span_id.bytes().all(|b| b == b'0') {
        return None;
    }
    if !is_lower_hex(flags, 2) {
        return None;
    }
    Some((trace_id.to_string(), span_id.to_string()))
}

/// One trace position: which trace, which span, and which span is its parent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceContext {
    pub trace_id: String,
    pub span_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
}

impl TraceContext {
    /// A brand new trace with no parent (the gateway is the root).
    pub fn new_root() -> Self {
        Self {
            trace_id: random_hex::<16>(),
            span_id: random_hex::<8>(),
            parent_span_id: None,
        }
    }

    /// Adopt an inbound `traceparent`, or start a new trace when it is absent
    /// or malformed. The inbound span id becomes this span's parent so peer
    /// hops stay in one waterfall.
    pub fn from_header(value: Option<&str>) -> Self {
        match value.and_then(parse_traceparent) {
            Some((trace_id, parent)) => Self {
                trace_id,
                span_id: random_hex::<8>(),
                parent_span_id: Some(parent),
            },
            None => Self::new_root(),
        }
    }

    /// A child span that stays inside this trace.
    pub fn child(&self) -> Self {
        Self {
            trace_id: self.trace_id.clone(),
            span_id: random_hex::<8>(),
            parent_span_id: Some(self.span_id.clone()),
        }
    }

    /// The header value to send to the next hop.
    pub fn to_traceparent(&self) -> String {
        format!(
            "00-{}-{}-{}",
            self.trace_id, self.span_id, TRACEPARENT_FLAGS
        )
    }

    /// The 32-hex trace id, for UI lookups and span records.
    pub fn hex_trace_id(&self) -> &str {
        &self.trace_id
    }
}

/// One recorded span.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpanRecord {
    pub trace_id: String,
    pub span_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_identity: Option<String>,
    pub status: String,
    /// Unix milliseconds at span start.
    pub start_ms: i64,
    pub duration_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attributes: Option<serde_json::Value>,
}

impl SpanRecord {
    /// A span in `status` that started at `start_ms` and ran `duration_ms`.
    pub fn new(
        ctx: &TraceContext,
        name: &str,
        started: Instant,
        status: &str,
    ) -> Self {
        Self {
            trace_id: ctx.trace_id.clone(),
            span_id: ctx.span_id.clone(),
            parent_span_id: ctx.parent_span_id.clone(),
            name: name.to_string(),
            node_id: None,
            caller_identity: None,
            status: status.to_string(),
            start_ms: now_ms() - started.elapsed().as_millis() as i64,
            duration_ms: started.elapsed().as_millis() as i64,
            attributes: None,
        }
    }

    pub fn with_node(mut self, node_id: impl Into<String>) -> Self {
        self.node_id = Some(node_id.into());
        self
    }

    pub fn with_caller(mut self, caller: Option<String>) -> Self {
        self.caller_identity = caller;
        self
    }

    pub fn with_attributes(mut self, attributes: serde_json::Value) -> Self {
        self.attributes = Some(attributes);
        self
    }
}

/// Fire-and-forget span write for request handlers. The write never blocks the
/// caller and a store error is only logged at debug level.
pub fn record_async(
    traces: std::sync::Arc<TraceStore>,
    ctx: TraceContext,
    name: &'static str,
    started: Instant,
    ok: bool,
    attributes: serde_json::Value,
    node: Option<String>,
) {
    let mut span = SpanRecord::new(&ctx, name, started, span_status(ok)).with_attributes(attributes);
    if let Some(node) = node {
        span = span.with_node(node);
    }
    tokio::spawn(async move {
        if let Err(error) = traces.record(span).await {
            tracing::debug!(error = %error, "could not record trace span");
        }
    });
}

/// One row of the recent-traces list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceSummary {
    pub trace_id: String,
    pub root_name: String,
    pub started_at_ms: i64,
    pub duration_ms: i64,
    pub span_count: usize,
    /// `ok` unless any span in the trace failed.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_identity: Option<String>,
}

/// A page of recent traces plus the unpaged total.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceSummaries {
    pub traces: Vec<TraceSummary>,
    pub total: usize,
}

/// Wall clock in Unix milliseconds.
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `ok` or `error`, the only two statuses the store writes.
pub fn span_status(ok: bool) -> &'static str {
    if ok { "ok" } else { "error" }
}

/// Stopwatch for one span. The start instant is captured on construction.
#[derive(Debug)]
pub struct SpanTimer {
    start: Instant,
}

impl SpanTimer {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }

    /// Milliseconds since the timer started.
    pub fn elapsed_ms(&self) -> i64 {
        self.start.elapsed().as_millis() as i64
    }

    /// Unix milliseconds at which this span started.
    pub fn started_at_ms(&self) -> i64 {
        now_ms() - self.elapsed_ms()
    }

    /// Build the finished record from this timer.
    pub fn finish(&self, ctx: &TraceContext, name: &str, ok: bool) -> SpanRecord {
        SpanRecord {
            trace_id: ctx.trace_id.clone(),
            span_id: ctx.span_id.clone(),
            parent_span_id: ctx.parent_span_id.clone(),
            name: name.to_string(),
            node_id: None,
            caller_identity: None,
            status: span_status(ok).to_string(),
            start_ms: self.started_at_ms(),
            duration_ms: self.elapsed_ms(),
            attributes: None,
        }
    }
}

impl Default for SpanTimer {
    fn default() -> Self {
        Self::new()
    }
}

/// Bounded span store backed by the daemon's SQLite database.
pub struct TraceStore {
    store: Arc<Store>,
    max_traces: usize,
    ttl: Duration,
}

impl TraceStore {
    pub fn new(store: Arc<Store>, config: &TraceConfig) -> Self {
        Self {
            store,
            // `0` means "no count bound"; the TTL still applies.
            max_traces: if config.max_traces == 0 {
                usize::MAX
            } else {
                config.max_traces
            },
            ttl: Duration::from_secs(config.ttl_hours.saturating_mul(3600)),
        }
    }

    pub fn max_traces(&self) -> usize {
        self.max_traces
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Write one span. A repeated `(trace_id, span_id)` overwrites the earlier row.
    pub async fn record(&self, span: SpanRecord) -> anyhow::Result<()> {
        let store = Arc::clone(&self.store);
        store
            .run_blocking(move |s| s.insert_span(&span))
            .await
    }

    /// Recent traces, newest first.
    pub async fn recent(&self, limit: usize, offset: usize) -> anyhow::Result<TraceSummaries> {
        let store = Arc::clone(&self.store);
        let (traces, total) = store
            .run_blocking(move |s| s.list_trace_summaries(limit, offset))
            .await?;
        Ok(TraceSummaries { traces, total })
    }

    /// Every span of one trace, ordered by start time.
    pub async fn spans(&self, trace_id: &str) -> anyhow::Result<Vec<SpanRecord>> {
        let store = Arc::clone(&self.store);
        let id = trace_id.to_string();
        store.run_blocking(move |s| s.list_spans(&id)).await
    }

    /// Drop traces past the count bound or older than the TTL. Returns the
    /// number of traces removed.
    pub async fn prune(&self) -> anyhow::Result<usize> {
        let store = Arc::clone(&self.store);
        let max_traces = self.max_traces;
        let cutoff = now_ms() - self.ttl.as_millis() as i64;
        store
            .run_blocking(move |s| s.prune_traces(max_traces, cutoff))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store() -> (tempfile::TempDir, Arc<Store>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("trace.db")).unwrap());
        (dir, store)
    }

    fn span(trace: &str, span_id: &str, parent: Option<&str>, name: &str, start: i64, dur: i64, status: &str) -> SpanRecord {
        SpanRecord {
            trace_id: trace.to_string(),
            span_id: span_id.to_string(),
            parent_span_id: parent.map(str::to_string),
            name: name.to_string(),
            node_id: Some("node-a".into()),
            caller_identity: Some("alice@tailnet".into()),
            status: status.to_string(),
            start_ms: start,
            duration_ms: dur,
            attributes: None,
        }
    }

    #[test]
    fn traceparent_round_trips_and_rejects_bad_input() {
        let root = TraceContext::new_root();
        assert_eq!(root.trace_id.len(), 32);
        assert_eq!(root.span_id.len(), 16);
        assert!(root.parent_span_id.is_none());

        let header = root.to_traceparent();
        assert!(header.starts_with("00-"));
        assert!(header.ends_with("-01"));
        let (trace_id, span_id) = parse_traceparent(&header).expect("own header must parse");
        assert_eq!(trace_id, root.trace_id);
        assert_eq!(span_id, root.span_id);

        // An inbound header becomes the parent of a fresh child span.
        let inbound = TraceContext::from_header(Some(&header));
        assert_eq!(inbound.trace_id, root.trace_id);
        assert_eq!(inbound.parent_span_id.as_deref(), Some(root.span_id.as_str()));
        assert_ne!(inbound.span_id, root.span_id);
        assert!(inbound.to_traceparent().starts_with(&format!("00-{}-", root.trace_id)));

        let child = root.child();
        assert_eq!(child.trace_id, root.trace_id);
        assert_eq!(child.parent_span_id.as_deref(), Some(root.span_id.as_str()));

        // Malformed values never panic and never half-parse.
        let zero_trace = format!("00-{}-{}-01", "0".repeat(32), "1".repeat(16));
        for bad in [
            "",
            "00",
            "00-abc-def-01",
            &zero_trace,
            &format!("ff-{}-{}-01", "1".repeat(32), "1".repeat(16)),
            &format!("00-{}-{}-01", "A".repeat(32), "1".repeat(16)),
            &format!("00-{}-{}-zz", "1".repeat(32), "1".repeat(16)),
            &format!("00-{}-{}", "1".repeat(32), "1".repeat(16)),
        ] {
            assert!(parse_traceparent(bad).is_none(), "accepted {bad:?}");
        }

        // A missing or broken header starts a fresh trace instead of failing.
        let fresh = TraceContext::from_header(Some("garbage"));
        assert!(fresh.parent_span_id.is_none());
        assert_eq!(fresh.trace_id.len(), 32);
    }

    #[tokio::test]
    async fn span_tree_reconstructs_summary_status_and_duration() {
        let (_dir, store) = test_store();
        let traces = TraceStore::new(
            Arc::clone(&store),
            &TraceConfig {
                enabled: true,
                max_traces: 100,
                ttl_hours: 24,
            },
        );

        let root = TraceContext::new_root();
        let tid = root.trace_id.clone();
        traces
            .record(span(&tid, &root.span_id, None, SPAN_AUTO_CLASSIFY, 1_000, 5, "ok"))
            .await
            .unwrap();
        let classify = root.child();
        traces
            .record(span(&tid, &classify.span_id, Some(&root.span_id), SPAN_PREFIX_LOOKUP, 1_010, 40, "ok"))
            .await
            .unwrap();
        let decode = classify.child();
        traces
            .record(span(&tid, &decode.span_id, Some(&classify.span_id), SPAN_LLM_DECODE, 1_060, 100, "error"))
            .await
            .unwrap();
        let proxy = classify.child();
        traces
            .record(span(&tid, &proxy.span_id, Some(&classify.span_id), SPAN_TAILSCALE_PROXY, 1_005, 10, "ok"))
            .await
            .unwrap();

        let summaries = traces.recent(10, 0).await.unwrap();
        assert_eq!(summaries.total, 1);
        let summary = &summaries.traces[0];
        assert_eq!(summary.trace_id, tid);
        assert_eq!(summary.root_name, SPAN_AUTO_CLASSIFY);
        assert_eq!(summary.span_count, 4);
        assert_eq!(summary.started_at_ms, 1_000);
        // Last end (1_160) minus first start (1_000).
        assert_eq!(summary.duration_ms, 160);
        assert_eq!(summary.status, "error");
        assert_eq!(summary.node_id.as_deref(), Some("node-a"));
        assert_eq!(summary.caller_identity.as_deref(), Some("alice@tailnet"));

        let spans = traces.spans(&tid).await.unwrap();
        assert_eq!(spans.len(), 4);
        assert_eq!(spans[0].name, SPAN_AUTO_CLASSIFY);
        assert_eq!(spans[1].name, SPAN_TAILSCALE_PROXY);
        assert_eq!(spans[3].name, SPAN_LLM_DECODE);
        assert!(spans.iter().all(|s| s.parent_span_id.is_some() || s.name == SPAN_AUTO_CLASSIFY));

        // Retrying one span overwrites instead of duplicating.
        traces
            .record(span(&tid, &decode.span_id, Some(&classify.span_id), SPAN_LLM_DECODE, 1_060, 120, "ok"))
            .await
            .unwrap();
        let spans = traces.spans(&tid).await.unwrap();
        assert_eq!(spans.len(), 4);
        assert_eq!(spans[3].duration_ms, 120);
        assert_eq!(traces.recent(10, 0).await.unwrap().traces[0].status, "ok");

        assert!(traces.spans("missing").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn prune_drops_old_traces_by_count_and_by_ttl() {
        let (_dir, store) = test_store();
        let traces = TraceStore::new(
            Arc::clone(&store),
            &TraceConfig {
                enabled: true,
                max_traces: 2,
                ttl_hours: 1,
            },
        );
        let base = now_ms() - 10_000;
        for i in 0..4 {
            let ctx = TraceContext::new_root();
            let start = base + i * 100;
            traces
                .record(span(&ctx.trace_id, &ctx.span_id, None, SPAN_MCP_EXEC, start, 5, "ok"))
                .await
                .unwrap();
        }
        assert_eq!(traces.recent(10, 0).await.unwrap().total, 4);

        // Keep the two newest by start time.
        let removed = traces.prune().await.unwrap();
        assert_eq!(removed, 2);
        let kept = traces.recent(10, 0).await.unwrap();
        assert_eq!(kept.total, 2);
        assert_eq!(kept.traces[0].started_at_ms, base + 300);

        // A trace older than the TTL goes even when the count bound allows it.
        let old = TraceContext::new_root();
        let ancient = now_ms() - 7_200_000;
        traces
            .record(span(&old.trace_id, &old.span_id, None, SPAN_MCP_EXEC, ancient, 5, "ok"))
            .await
            .unwrap();
        assert_eq!(traces.recent(10, 0).await.unwrap().total, 3);
        assert_eq!(traces.prune().await.unwrap(), 1);
        assert!(traces.spans(&old.trace_id).await.unwrap().is_empty());
    }

    #[test]
    fn page_offset_and_summary_are_stable() {
        let (_dir, store) = test_store();
        let traces = TraceStore::new(
            Arc::clone(&store),
            &TraceConfig {
                enabled: true,
                max_traces: 100,
                ttl_hours: 24,
            },
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            for i in 0..5 {
                let ctx = TraceContext::new_root();
                traces
                    .record(span(&ctx.trace_id, &ctx.span_id, None, SPAN_PIPELINE_STAGE, 100 + i, 1, "ok"))
                    .await
                    .unwrap();
            }
            let page = traces.recent(2, 2).await.unwrap();
            assert_eq!(page.total, 5);
            assert_eq!(page.traces.len(), 2);
            let counts: Vec<i64> = page.traces.iter().map(|t| t.started_at_ms).collect();
            assert!(counts[0] > counts[1]);
        });
    }

    #[test]
    fn span_timer_and_status_helpers_agree() {
        assert_eq!(span_status(true), "ok");
        assert_eq!(span_status(false), "error");
        let timer = SpanTimer::new();
        let ctx = TraceContext::new_root();
        let record = timer.finish(&ctx, SPAN_CRITIC_LOOP, true);
        assert_eq!(record.trace_id, ctx.trace_id);
        assert_eq!(record.span_id, ctx.span_id);
        assert_eq!(record.status, "ok");
        assert!(record.start_ms <= now_ms());
        assert!(record.duration_ms >= 0);
        assert!(timer.elapsed_ms() >= 0);
    }
}
