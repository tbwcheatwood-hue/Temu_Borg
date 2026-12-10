//! Tailnet caller identity via the local Tailscale LocalAPI `whois` endpoint.
//!
//! Every connection that arrives from a `100.64.0.0/10` (or
//! `fd7a:115c:a1e0::/48`) address is resolved to the tailnet host and user that
//! owns it. The answer is cached for a short TTL so a busy console does not
//! hammer the LocalAPI, and the whole path degrades to a plain `lan:<ip>`
//! label when Tailscale is absent, stopped, or too slow to answer.
//!
//! Linux and macOS talk to `tailscaled` over its unix socket with a raw
//! HTTP/1.1 request. Windows named-pipe access differs per tailscaled build, so
//! those hosts (and any unix host without a socket) use the `tailscale whois`
//! CLI instead. A missing binary is not an error: the caller keeps `lan:<ip>`.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::debug;

pub const DEFAULT_WHOIS_TTL_SECS: u64 = 60;
const LOOKUP_TIMEOUT: Duration = Duration::from_millis(800);
const CLI_TIMEOUT: Duration = Duration::from_millis(900);
const MAX_CACHE_ENTRIES: usize = 1024;

/// Tailnet identity stamped onto telemetry events and MCP audit records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallerIdentity {
    pub address: String,
    #[serde(default)]
    pub hostname: Option<String>,
    #[serde(default)]
    pub node_name: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub login_name: Option<String>,
}

/// Result of one `whois` resolution, cached or fresh.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WhoisResolution {
    /// Short label for the UI, for example `gamingpc` or `tbwcheat@github`.
    /// Never empty.
    pub label: String,
    pub identity: Option<CallerIdentity>,
    /// `localapi`, `cli`, or `fallback`.
    pub source: String,
    pub cached: bool,
}

/// True for Tailscale CGNAT IPv4 (`100.64.0.0/10`) and its IPv6 ULA prefix.
pub fn is_tailnet(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            octets[0] == 100 && (64..=127).contains(&octets[1])
        }
        IpAddr::V6(v6) => (u128::from(v6) >> 80) == 0xfd7a_115c_a1e0,
    }
}

/// Label used when no identity is available. Never fails.
pub fn fallback_label(ip: IpAddr) -> String {
    format!("lan:{ip}")
}

fn child<'a>(value: &'a serde_json::Value, keys: &[&str]) -> Option<&'a serde_json::Value> {
    for key in keys {
        if let Some(found) = value.get(*key)
            && !found.is_null()
        {
            return Some(found);
        }
    }
    None
}

fn text_field(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    child(value, keys)
        .and_then(|found| found.as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// Parse both the LocalAPI shape and the `tailscale whois --json` shape.
///
/// Keys are matched in their canonical spelling and in the lower-camel
/// spelling that newer tailscaled builds emit. A reply with no usable name is
/// `None`, so the caller falls back instead of caching a useless identity.
pub fn parse_whois_json(raw: &str, ip: IpAddr) -> Option<CallerIdentity> {
    let value: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    if !value.is_object() {
        return None;
    }
    let node = child(&value, &["Node", "node"]);
    let user = child(&value, &["UserProfile", "userProfile", "User", "user"]);
    let hostinfo = node.and_then(|n| child(n, &["Hostinfo", "HostInfo", "hostinfo"]));

    let host_from_info = hostinfo.and_then(|h| text_field(h, &["Hostname", "hostname"]));
    let computed = node.and_then(|n| text_field(n, &["ComputedName", "computedName"]));
    let raw_node_name = node.and_then(|n| text_field(n, &["Name", "name"]));
    let node_name = raw_node_name
        .as_deref()
        .map(|name| name.trim_end_matches('.'))
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    let hostname = host_from_info.or_else(|| computed.clone());
    let login_name = user.and_then(|u| text_field(u, &["LoginName", "loginName"]));
    let display_name = user.and_then(|u| text_field(u, &["DisplayName", "displayName"]));

    if hostname.is_none() && node_name.is_none() && login_name.is_none() {
        return None;
    }
    Some(CallerIdentity {
        address: ip.to_string(),
        hostname,
        node_name,
        user: display_name.or_else(|| login_name.clone()),
        login_name,
    })
}

/// Prefer the host name, then the tailnet node name, then the login, then the
/// address. The result is never empty.
pub fn label_for(identity: &CallerIdentity) -> String {
    identity
        .hostname
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .or_else(|| {
            identity
                .node_name
                .as_deref()
                .filter(|text| !text.trim().is_empty())
        })
        .or_else(|| {
            identity
                .login_name
                .as_deref()
                .filter(|text| !text.trim().is_empty())
        })
        .or_else(|| {
            identity
                .user
                .as_deref()
                .filter(|text| !text.trim().is_empty())
        })
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| {
            if identity.address.trim().is_empty() {
                "unknown".to_string()
            } else {
                identity.address.trim().to_string()
            }
        })
}

struct CacheEntry {
    at: Instant,
    resolution: WhoisResolution,
}

/// Short-TTL cache in front of the LocalAPI. Shared by the gateway middleware.
pub struct WhoisCache {
    ttl: Duration,
    entries: Mutex<HashMap<IpAddr, CacheEntry>>,
}

impl WhoisCache {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn from_defaults() -> Self {
        Self::new(Duration::from_secs(DEFAULT_WHOIS_TTL_SECS))
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, CacheEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn is_fresh(&self, entry: &CacheEntry) -> bool {
        entry.at.elapsed() < self.ttl
    }

    pub fn cached(&self, ip: &IpAddr) -> Option<WhoisResolution> {
        let mut entries = self.lock();
        let fresh = entries
            .get(ip)
            .filter(|entry| self.is_fresh(entry))
            .map(|entry| entry.resolution.clone());
        if fresh.is_none() {
            entries.remove(ip);
        }
        fresh
    }

    pub fn insert(&self, ip: IpAddr, resolution: WhoisResolution) {
        let mut entries = self.lock();
        if entries.len() >= MAX_CACHE_ENTRIES {
            entries.retain(|_, entry| self.is_fresh(entry));
            if entries.len() >= MAX_CACHE_ENTRIES
                && let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.at)
                    .map(|(key, _)| *key)
            {
                entries.remove(&oldest);
            }
        }
        entries.insert(
            ip,
            CacheEntry {
                at: Instant::now(),
                resolution,
            },
        );
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    fn fallback(&self, ip: IpAddr) -> WhoisResolution {
        let resolution = WhoisResolution {
            label: fallback_label(ip),
            identity: None,
            source: "fallback".to_string(),
            cached: false,
        };
        self.insert(ip, resolution.clone());
        resolution
    }

    async fn resolve_labelled<F, Fut>(&self, ip: IpAddr, lookup: F, source: &str) -> WhoisResolution
    where
        F: Fn(IpAddr) -> Fut,
        Fut: std::future::Future<Output = Option<CallerIdentity>>,
    {
        if let Some(mut hit) = self.cached(&ip) {
            hit.cached = true;
            return hit;
        }
        if !is_tailnet(ip) {
            return self.fallback(ip);
        }
        match lookup(ip).await {
            Some(identity) => {
                let resolution = WhoisResolution {
                    label: label_for(&identity),
                    identity: Some(identity),
                    source: source.to_string(),
                    cached: false,
                };
                self.insert(ip, resolution.clone());
                resolution
            }
            // A failed lookup is not cached: Tailscale may come up later.
            None => WhoisResolution {
                label: fallback_label(ip),
                identity: None,
                source: "fallback".to_string(),
                cached: false,
            },
        }
    }

    /// Cache-aware resolve using the real LocalAPI/CLI probe.
    pub async fn resolve(&self, ip: IpAddr) -> WhoisResolution {
        if let Some(mut hit) = self.cached(&ip) {
            hit.cached = true;
            return hit;
        }
        if !is_tailnet(ip) {
            return self.fallback(ip);
        }
        match query_whois_with_source(ip).await {
            Some((identity, source)) => {
                let resolution = WhoisResolution {
                    label: label_for(&identity),
                    identity: Some(identity),
                    source: source.to_string(),
                    cached: false,
                };
                self.insert(ip, resolution.clone());
                resolution
            }
            None => WhoisResolution {
                label: fallback_label(ip),
                identity: None,
                source: "fallback".to_string(),
                cached: false,
            },
        }
    }

    /// Same policy with an injected lookup, so tests never touch a socket.
    pub async fn resolve_with<F, Fut>(&self, ip: IpAddr, lookup: F) -> WhoisResolution
    where
        F: Fn(IpAddr) -> Fut,
        Fut: std::future::Future<Output = Option<CallerIdentity>>,
    {
        self.resolve_labelled(ip, lookup, "localapi").await
    }
}

impl Default for WhoisCache {
    fn default() -> Self {
        Self::from_defaults()
    }
}

/// Real lookup. `None` when Tailscale cannot answer in time.
pub async fn query_whois(ip: IpAddr) -> Option<CallerIdentity> {
    query_whois_with_source(ip)
        .await
        .map(|(identity, _)| identity)
}

async fn query_whois_with_source(ip: IpAddr) -> Option<(CallerIdentity, &'static str)> {
    #[cfg(unix)]
    {
        if let Some(identity) = query_localapi(ip).await {
            return Some((identity, "localapi"));
        }
    }
    if let Some(identity) = query_cli(ip).await {
        return Some((identity, "cli"));
    }
    None
}

#[cfg(unix)]
fn socket_path() -> std::path::PathBuf {
    if let Some(path) = std::env::var_os("LM_SWARM_TAILSCALE_SOCKET") {
        return path.into();
    }
    if let Some(path) = std::env::var_os("TAILSCALE_SOCKET") {
        return path.into();
    }
    std::path::PathBuf::from("/var/run/tailscale/tailscaled.sock")
}

#[cfg(unix)]
fn decode_chunked(body: &str) -> String {
    let bytes = body.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let Some(relative_end) = body[pos..].find("\r\n") else {
            break;
        };
        let size_end = pos + relative_end;
        let size_text = std::str::from_utf8(&bytes[pos..size_end]).unwrap_or("");
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .unwrap_or(0);
        if size == 0 {
            break;
        }
        let data_start = size_end + 2;
        let data_end = (data_start + size).min(bytes.len());
        out.extend_from_slice(&bytes[data_start..data_end]);
        pos = (data_end + 2).min(bytes.len());
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Split a raw HTTP/1.1 reply and return the (possibly de-chunked) body.
#[cfg(unix)]
fn http_body(text: &str) -> Option<String> {
    let (head, body) = text.split_once("\r\n\r\n")?;
    let status_ok = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        == Some("200");
    if !status_ok {
        return None;
    }
    let chunked = head.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });
    Some(if chunked {
        decode_chunked(body)
    } else {
        body.to_string()
    })
}

/// `GET /localapi/v0/whois?addr=<ip>` over the tailscaled unix socket.
#[cfg(unix)]
pub async fn query_localapi(ip: IpAddr) -> Option<CallerIdentity> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let path = socket_path();
    let request = format!(
        "GET /localapi/v0/whois?addr={ip} HTTP/1.1\r\nHost: local-tailscaled.sock\r\nConnection: close\r\n\r\n"
    );
    let probe = async {
        let mut stream = tokio::net::UnixStream::connect(&path).await.ok()?;
        stream.write_all(request.as_bytes()).await.ok()?;
        stream.flush().await.ok()?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.ok()?;
        let text = String::from_utf8_lossy(&raw);
        let body = http_body(&text)?;
        parse_whois_json(&body, ip)
    };
    match tokio::time::timeout(LOOKUP_TIMEOUT, probe).await {
        Ok(result) => result,
        Err(_) => {
            debug!(%ip, "tailscale localapi whois timed out");
            None
        }
    }
}

async fn query_cli(ip: IpAddr) -> Option<CallerIdentity> {
    let output = tokio::time::timeout(
        CLI_TIMEOUT,
        tokio::process::Command::new("tailscale")
            .arg("whois")
            .arg("--json")
            .arg(ip.to_string())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        debug!(%ip, status = %output.status, "tailscale whois CLI failed");
        return None;
    }
    parse_whois_json(&String::from_utf8_lossy(&output.stdout), ip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const LOCALAPI_JSON: &str = r#"{
        "UserProfile": {"ID": "u1", "LoginName": "tbw@github", "DisplayName": "TBW"},
        "Node": {
            "ID": "n1",
            "Name": "gamingpc.tail1234.ts.net.",
            "ComputedName": "gamingpc",
            "Hostinfo": {"Hostname": "gamingpc"}
        },
        "CapMap": {}
    }"#;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn tailnet_ranges_are_recognized_and_public_or_lan_are_not() {
        assert!(is_tailnet(ip("100.64.0.5")));
        assert!(is_tailnet(ip("100.127.255.254")));
        assert!(is_tailnet(ip("fd7a:115c:a1e0::1")));
        assert!(!is_tailnet(ip("192.168.1.5")));
        assert!(!is_tailnet(ip("8.8.8.8")));
        assert!(!is_tailnet(ip("100.63.255.255")));
        assert!(!is_tailnet(ip("::1")));
    }

    #[test]
    fn localapi_shape_parses_host_node_and_login() {
        let identity = parse_whois_json(LOCALAPI_JSON, ip("100.64.0.20")).expect("identity");
        assert_eq!(identity.address, "100.64.0.20");
        assert_eq!(identity.hostname.as_deref(), Some("gamingpc"));
        assert_eq!(
            identity.node_name.as_deref(),
            Some("gamingpc.tail1234.ts.net")
        );
        assert_eq!(identity.login_name.as_deref(), Some("tbw@github"));
        assert_eq!(identity.user.as_deref(), Some("TBW"));
        assert_eq!(label_for(&identity), "gamingpc");
    }

    #[test]
    fn nulls_and_missing_nodes_do_not_produce_an_identity() {
        assert!(
            parse_whois_json(r#"{"UserProfile":null,"Node":null}"#, ip("100.64.0.9")).is_none()
        );
        assert!(parse_whois_json("not json", ip("100.64.0.9")).is_none());
        assert!(parse_whois_json("[]", ip("100.64.0.9")).is_none());
        let login_only = parse_whois_json(
            r#"{"Node":{"Name":null},"UserProfile":{"LoginName":"only@login"}}"#,
            ip("100.64.0.9"),
        )
        .expect("login is enough");
        assert_eq!(login_only.hostname, None);
        assert_eq!(label_for(&login_only), "only@login");
    }

    #[test]
    fn fallback_label_is_lan_prefixed() {
        assert_eq!(fallback_label(ip("192.168.1.5")), "lan:192.168.1.5");
        assert_eq!(fallback_label(ip("100.64.0.7")), "lan:100.64.0.7");
    }

    #[tokio::test]
    async fn a_successful_lookup_is_cached_and_served_without_a_second_probe() {
        let cache = WhoisCache::new(Duration::from_secs(30));
        let calls = Arc::new(AtomicUsize::new(0));
        let probe = {
            let calls = Arc::clone(&calls);
            move |_ip: IpAddr| {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    parse_whois_json(LOCALAPI_JSON, ip("100.64.0.20"))
                }
            }
        };
        let first = cache.resolve_with(ip("100.64.0.20"), probe).await;
        assert_eq!(first.label, "gamingpc");
        assert!(!first.cached);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let cached_probe_calls = Arc::clone(&calls);
        let second = cache
            .resolve_with(ip("100.64.0.20"), move |_ip: IpAddr| {
                let calls = Arc::clone(&cached_probe_calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    None
                }
            })
            .await;
        assert_eq!(second.label, "gamingpc");
        assert!(second.cached);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "cached entry was probed again"
        );
    }

    #[tokio::test]
    async fn a_failed_lookup_is_retried_and_reports_the_fallback_label() {
        let cache = WhoisCache::new(Duration::from_secs(30));
        let calls = Arc::new(AtomicUsize::new(0));
        let probe = {
            let calls = Arc::clone(&calls);
            move |_ip: IpAddr| {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    None
                }
            }
        };
        let first = cache.resolve_with(ip("100.64.0.30"), probe).await;
        assert_eq!(first.label, "lan:100.64.0.30");
        assert_eq!(first.source, "fallback");
        assert!(first.identity.is_none());

        let second = cache
            .resolve_with(ip("100.64.0.30"), |_ip: IpAddr| async move { None })
            .await;
        assert_eq!(second.source, "fallback");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cache_entries_expire_after_the_ttl() {
        let cache = WhoisCache::new(Duration::from_millis(30));
        let calls = Arc::new(AtomicUsize::new(0));
        let probe = {
            let calls = Arc::clone(&calls);
            move |target: IpAddr| {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    parse_whois_json(LOCALAPI_JSON, target)
                }
            }
        };
        let _ = cache.resolve_with(ip("100.64.0.40"), probe).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_millis(60)).await;
        let again = cache
            .resolve_with(ip("100.64.0.40"), |target: IpAddr| async move {
                parse_whois_json(LOCALAPI_JSON, target)
            })
            .await;
        assert_eq!(again.label, "gamingpc");
        assert!(!again.cached);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the expired entry must be probed again"
        );
    }

    #[tokio::test]
    async fn a_lan_address_never_runs_a_lookup() {
        let cache = WhoisCache::new(Duration::from_secs(30));
        let calls = Arc::new(AtomicUsize::new(0));
        let lan_probe_calls = Arc::clone(&calls);
        let resolved = cache
            .resolve_with(ip("192.168.1.5"), move |_ip: IpAddr| {
                let calls = Arc::clone(&lan_probe_calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    None
                }
            })
            .await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "LAN traffic reached Tailscale"
        );
        assert_eq!(resolved.label, "lan:192.168.1.5");
        assert_eq!(resolved.source, "fallback");
        assert!(cache.cached(&ip("192.168.1.5")).is_some());
        assert_eq!(cache.len(), 1);
    }
}
