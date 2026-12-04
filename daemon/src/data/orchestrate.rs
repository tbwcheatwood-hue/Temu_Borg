//! Request helpers for the orchestration API. Handlers live next to the gateway
//! so this module does not form an import cycle.

use crate::config::OrchestratorMode;

pub fn user_text(body: &serde_json::Value) -> String {
    body.get("messages")
        .and_then(|messages| messages.as_array())
        .and_then(|messages| {
            messages.iter().rev().find(|message| message.get("role").and_then(|role| role.as_str()) == Some("user"))
        })
        .and_then(|message| message.get("content").and_then(|content| content.as_str()))
        .unwrap_or("")
        .to_string()
}

pub fn requested_mode(body: &serde_json::Value, fallback: OrchestratorMode) -> OrchestratorMode {
    body.get("temu_borg")
        .and_then(|meta| meta.get("mode"))
        .and_then(|mode| mode.as_str())
        .and_then(OrchestratorMode::parse)
        .unwrap_or(fallback)
}

pub fn wants_orchestration(body: &serde_json::Value) -> bool {
    let model = body.get("model").and_then(|model| model.as_str()).unwrap_or("");
    if model == "swarm/auto" || model == "swarm/orchestrate" {
        return true;
    }
    body.get("temu_borg").and_then(|meta| meta.get("orchestrate")).and_then(|flag| flag.as_bool()).unwrap_or(false)
}

pub fn strip_meta(body: &mut serde_json::Value) {
    if let Some(object) = body.as_object_mut() {
        object.remove("temu_borg");
    }
}

pub fn is_loopback_peer(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Only `localhost` / loopback `Origin` headers (or absent `Origin` for non-browser clients) are allowed.
pub fn is_loopback_origin(origin: Option<&str>) -> bool {
    let Some(origin) = origin.map(str::trim).filter(|value| !value.is_empty()) else {
        return true;
    };
    if origin.eq_ignore_ascii_case("null") {
        return false;
    }
    let without_scheme = origin.split_once("://").map(|(_, rest)| rest).unwrap_or(origin);
    let hostport = without_scheme.split('/').next().unwrap_or("");
    let hostname = hostname_of(hostport);
    hostname.eq_ignore_ascii_case("localhost")
        || hostname
            .parse::<std::net::IpAddr>()
            .is_ok_and(is_loopback_peer)
}

/// Local and private origins may open the telemetry socket. A public page may not.
pub fn origin_allowed(origin: Option<&str>, host: Option<&str>) -> bool {
    let Some(origin) = origin.map(str::trim).filter(|value| !value.is_empty()) else {
        return true;
    };
    if origin.eq_ignore_ascii_case("null") {
        return false;
    }
    let without_scheme = origin.split_once("://").map(|(_, rest)| rest).unwrap_or(origin);
    let hostport = without_scheme.split('/').next().unwrap_or("");
    let hostname = hostname_of(hostport);
    if let Some(request_host) = host.map(hostname_of)
        && !request_host.is_empty()
        && hostname.eq_ignore_ascii_case(request_host)
    {
        return true;
    }
    local_host(hostname)
}

fn hostname_of(hostport: &str) -> &str {
    let hostport = hostport.trim();
    if let Some(rest) = hostport.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    match hostport.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|ch| ch.is_ascii_digit()) => host,
        _ => hostport,
    }
}

fn local_host(hostname: &str) -> bool {
    if hostname.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let trimmed = hostname.trim_end_matches('.');
    if trimmed.to_ascii_lowercase().ends_with(".ts.net") && trimmed.len() > 7 {
        return true;
    }
    let Ok(ip) = hostname.parse::<std::net::IpAddr>() else {
        return false;
    };
    match ip {
        std::net::IpAddr::V4(ip) => {
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || crate::discovery::interfaces::is_tailscale_cgnat(ip)
        }
        std::net::IpAddr::V6(ip) => {
            if is_tunnel(ip) {
                return false;
            }
            ip.is_loopback() || unique_local(ip) || link_local_v6(ip)
        }
    }
}

fn is_tunnel(ip: std::net::Ipv6Addr) -> bool {
    let segments = ip.segments();
    let teredo = segments[0] == 0x2001 && segments[1] == 0;
    let six_to_four = segments[0] == 0x2002;
    teredo || six_to_four || ip.to_ipv4_mapped().is_some()
}

fn unique_local(ip: std::net::Ipv6Addr) -> bool {
    ip.segments()[0] & 0xfe00 == 0xfc00
}

fn link_local_v6(ip: std::net::Ipv6Addr) -> bool {
    ip.segments()[0] & 0xffc0 == 0xfe80
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_and_teredo_origins_are_rejected() {
        assert!(origin_allowed(None, None));
        assert!(origin_allowed(Some("http://localhost:5173"), Some("127.0.0.1:8080")));
        assert!(origin_allowed(Some("http://192.168.1.20:5173"), Some("127.0.0.1:8080")));
        assert!(!origin_allowed(Some("https://evil.example"), Some("127.0.0.1:8080")));
        assert!(!origin_allowed(Some("http://[2001:0:5ef5:79fd:3442:1234:5678:9abc]"), None));
        assert!(!origin_allowed(Some("null"), None));
        assert!(origin_allowed(Some("http://10.0.0.8:8080"), Some("10.0.0.8:8080")));
    }

    #[test]
    fn simple_automatic_chat_stays_on_the_direct_path() {
        let body = serde_json::json!({
            "model": "demo",
            "messages": [{"role": "user", "content": "hello"}],
            "temu_borg": {"orchestrate": true, "mode": "automatic"}
        });
        assert!(wants_orchestration(&body));
        let class = crate::orchestrator::plan::classify("hello");
        assert!(crate::orchestrator::plan::prefers_direct(OrchestratorMode::Automatic, &class));
    }
}
