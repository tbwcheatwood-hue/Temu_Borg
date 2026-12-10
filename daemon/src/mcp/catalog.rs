//! MCP tool-catalog cache with `ttlMs` / `cacheScope` awareness.
//!
//! Streamable HTTP MCP servers may advertise how long a `tools/list` answer
//! stays valid (`ttlMs`) and who may reuse it (`cacheScope`: `public`,
//! `session`, or `private`). The cache keeps one catalog per worker node and
//! per external read-only server, so a swarm-wide tool listing does not fan out
//! to every peer on every request.
//!
//! A server that advertises nothing is cached for the configured default TTL,
//! never forever. Expired entries are a miss, and `invalidate` lets the
//! operator force a refresh through the admin API.

use crate::mcp::distributed::AdvertisedMcpTool;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Scope value used for a catalog fetched from a swarm worker node.
pub const WORKER_SCOPE: &str = "worker";
/// Scope value used for a catalog fetched from an external read-only server.
pub const EXTERNAL_SCOPE: &str = "external";
/// Cache scope assumed when the server does not send `cacheScope`.
pub const DEFAULT_CACHE_SCOPE: &str = "session";

/// Cache metadata carried by a `tools/list` result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogHints {
    /// `None` when the server did not advertise a TTL.
    pub ttl_ms: Option<u64>,
    /// `public` | `session` | `private`, when advertised.
    pub scope: Option<String>,
}

impl CatalogHints {
    /// Lifetime to apply, falling back to the configured default.
    pub fn effective_ttl(&self, default_ttl: Duration) -> Duration {
        match self.ttl_ms {
            Some(0) => Duration::ZERO,
            Some(ms) => Duration::from_millis(ms),
            None => default_ttl,
        }
    }

    /// Scope label stored with the entry.
    pub fn effective_scope(&self) -> String {
        self.scope
            .as_deref()
            .map(str::trim)
            .filter(|scope| !scope.is_empty())
            .map(|scope| scope.to_ascii_lowercase())
            .unwrap_or_else(|| DEFAULT_CACHE_SCOPE.to_string())
    }
}

/// Read `ttlMs` / `cacheScope` from a `tools/list` response. The hints may sit
/// at the top level of the result or inside a `result` envelope.
pub fn cache_hints(result: &Value) -> CatalogHints {
    let nested = result.get("result");
    let pick = |key: &str| -> Option<&Value> {
        result
            .get(key)
            .or_else(|| nested.and_then(|value| value.get(key)))
    };
    let ttl_ms = pick("ttlMs").and_then(parse_millis);
    let scope = pick("cacheScope")
        .and_then(Value::as_str)
        .map(|scope| scope.trim().to_ascii_lowercase())
        .filter(|scope| !scope.is_empty());
    CatalogHints { ttl_ms, scope }
}

fn parse_millis(value: &Value) -> Option<u64> {
    if let Some(ms) = value.as_u64() {
        return Some(ms);
    }
    if let Some(ms) = value.as_f64() {
        if ms.is_finite() && ms >= 0.0 {
            return Some(ms as u64);
        }
        return None;
    }
    value
        .as_str()
        .map(str::trim)
        .and_then(|text| text.parse::<u64>().ok())
}

/// One cached catalog.
struct Entry {
    tools: Arc<Vec<AdvertisedMcpTool>>,
    expires_at: Instant,
    scope: String,
}

/// Counters an operator can read without inspecting the cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CatalogStats {
    pub entries: usize,
    pub hits: u64,
    pub misses: u64,
    pub expired: u64,
    pub invalidated: u64,
}

/// Bounded, TTL-aware catalog cache. Cheap to share behind an `Arc`.
pub struct CatalogCache {
    default_ttl: Duration,
    entries: Mutex<HashMap<String, Entry>>,
    hits: AtomicU64,
    misses: AtomicU64,
    expired: AtomicU64,
    invalidated: AtomicU64,
}

impl CatalogCache {
    pub fn new(default_ttl: Duration) -> Self {
        Self {
            default_ttl,
            entries: Mutex::new(HashMap::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            expired: AtomicU64::new(0),
            invalidated: AtomicU64::new(0),
        }
    }

    /// Cache key for one worker node's catalog.
    pub fn key_for_worker(node_id: &str) -> String {
        format!("{WORKER_SCOPE}:{node_id}")
    }

    /// Cache key for one external read-only MCP server's catalog.
    pub fn key_for_external(server: &str) -> String {
        format!("{EXTERNAL_SCOPE}:{server}")
    }

    /// A live catalog, or `None` when the entry is absent or expired.
    pub fn get(&self, key: &str) -> Option<Arc<Vec<AdvertisedMcpTool>>> {
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap();
        match entries.get(key) {
            Some(entry) if entry.expires_at > now => {
                let tools = Arc::clone(&entry.tools);
                drop(entries);
                self.hits.fetch_add(1, Ordering::Relaxed);
                Some(tools)
            }
            Some(_) => {
                entries.remove(key);
                drop(entries);
                self.expired.fetch_add(1, Ordering::Relaxed);
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
            None => {
                drop(entries);
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// Store a catalog. A zero TTL stores nothing, because a catalog that is
    /// already stale would only hide the next fetch.
    pub fn put(&self, key: &str, tools: Vec<AdvertisedMcpTool>, hints: &CatalogHints) {
        let ttl = hints.effective_ttl(self.default_ttl);
        if ttl.is_zero() {
            self.entries.lock().unwrap().remove(key);
            return;
        }
        self.entries.lock().unwrap().insert(
            key.to_string(),
            Entry {
                tools: Arc::new(tools),
                expires_at: Instant::now() + ttl,
                scope: hints.effective_scope(),
            },
        );
    }

    /// Drop matching entries and return how many were removed.
    ///
    /// `scope` matches either the key family (`worker`, `external`) or the
    /// server-advertised cache scope (`public`, `session`, `private`).
    /// `None` clears everything.
    pub fn invalidate(&self, scope: Option<&str>) -> usize {
        let wanted = scope
            .map(str::trim)
            .filter(|scope| !scope.is_empty())
            .map(|scope| scope.to_ascii_lowercase());
        let mut entries = self.entries.lock().unwrap();
        let before = entries.len();
        match wanted.as_deref() {
            None => entries.clear(),
            Some(scope) => {
                let family = format!("{scope}:");
                entries.retain(|key, entry| {
                    !(key.starts_with(&family) || entry.scope == scope)
                });
            }
        }
        let removed = before - entries.len();
        drop(entries);
        self.invalidated
            .fetch_add(removed as u64, Ordering::Relaxed);
        removed
    }

    /// Drop exactly one key.
    pub fn invalidate_key(&self, key: &str) -> bool {
        let removed = self.entries.lock().unwrap().remove(key).is_some();
        if removed {
            self.invalidated.fetch_add(1, Ordering::Relaxed);
        }
        removed
    }

    pub fn stats(&self) -> CatalogStats {
        CatalogStats {
            entries: self.entries.lock().unwrap().len(),
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            expired: self.expired.load(Ordering::Relaxed),
            invalidated: self.invalidated.load(Ordering::Relaxed),
        }
    }
}

impl Default for CatalogCache {
    fn default() -> Self {
        Self::new(Duration::from_secs(300))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::distributed::PermissionTier;
    use serde_json::json;

    fn tool(name: &str, node: &str) -> AdvertisedMcpTool {
        AdvertisedMcpTool {
            name: name.to_string(),
            server: "test".into(),
            description: String::new(),
            input_schema: json!({}),
            permission_tier: PermissionTier::ReadOnly,
            node_id: node.into(),
            node_name: node.into(),
            os: "linux".into(),
            roles: Vec::new(),
            upstream: None,
        }
    }

    #[test]
    fn hints_are_read_from_the_root_and_from_inside_result() {
        let root = json!({"ttlMs": 1500, "cacheScope": "public"});
        assert_eq!(
            cache_hints(&root),
            CatalogHints {
                ttl_ms: Some(1500),
                scope: Some("public".into())
            }
        );
        let nested = json!({"result": {"ttlMs": "2500", "cacheScope": "Private"}});
        assert_eq!(
            cache_hints(&nested),
            CatalogHints {
                ttl_ms: Some(2500),
                scope: Some("private".into())
            }
        );
        assert_eq!(cache_hints(&json!({})), CatalogHints::default());
    }

    #[test]
    fn a_live_entry_is_a_hit_and_carries_the_advertised_ttl() {
        let cache = CatalogCache::new(Duration::from_secs(300));
        let key = CatalogCache::key_for_worker("aa");
        assert!(cache.get(&key).is_none());
        cache.put(&key, vec![tool("read_file", "aa")], &CatalogHints::default());
        let hit = cache.get(&key).expect("entry should be live");
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].name, "read_file");
        let stats = cache.stats();
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 1);
    }

    #[test]
    fn a_zero_ttl_entry_expires_immediately() {
        let cache = CatalogCache::new(Duration::from_secs(300));
        let key = CatalogCache::key_for_external("ntopng");
        cache.put(
            &key,
            vec![tool("flows", "ext")],
            &CatalogHints {
                ttl_ms: Some(1),
                scope: None,
            },
        );
        std::thread::sleep(Duration::from_millis(5));
        assert!(cache.get(&key).is_none());
        let stats = cache.stats();
        assert_eq!(stats.expired, 1);
        assert_eq!(stats.entries, 0);
    }

    #[test]
    fn a_zero_ttl_hint_stores_nothing() {
        let cache = CatalogCache::new(Duration::from_secs(300));
        let key = CatalogCache::key_for_external("ntopng");
        cache.put(
            &key,
            vec![tool("flows", "ext")],
            &CatalogHints {
                ttl_ms: Some(0),
                scope: None,
            },
        );
        assert_eq!(cache.stats().entries, 0);
    }

    #[test]
    fn invalidation_with_a_scope_drops_only_matching_entries() {
        let cache = CatalogCache::new(Duration::from_secs(300));
        let worker = CatalogCache::key_for_worker("aa");
        let external = CatalogCache::key_for_external("ntopng");
        cache.put(
            &worker,
            vec![tool("read_file", "aa")],
            &CatalogHints {
                ttl_ms: None,
                scope: Some("public".into()),
            },
        );
        cache.put(
            &external,
            vec![tool("flows", "ext")],
            &CatalogHints {
                ttl_ms: None,
                scope: Some("private".into()),
            },
        );
        assert_eq!(cache.invalidate(Some("external")), 1);
        assert!(cache.get(&external).is_none());
        assert!(cache.get(&worker).is_some());
        // A server cache scope also matches, not only the key family.
        assert_eq!(cache.invalidate(Some("public")), 1);
        assert_eq!(cache.stats().entries, 0);
        cache.put(&worker, vec![tool("read_file", "aa")], &CatalogHints::default());
        assert_eq!(cache.invalidate(None), 1);
        assert_eq!(cache.stats().entries, 0);
    }

    #[test]
    fn a_missing_ttl_uses_the_configured_default() {
        let cache = CatalogCache::new(Duration::from_millis(2));
        let key = CatalogCache::key_for_external("x");
        cache.put(&key, vec![tool("t", "x")], &CatalogHints::default());
        assert!(cache.get(&key).is_some());
        std::thread::sleep(Duration::from_millis(8));
        assert!(cache.get(&key).is_none());
    }
}
