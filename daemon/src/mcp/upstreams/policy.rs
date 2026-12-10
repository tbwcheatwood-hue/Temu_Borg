//! Namespace and permission policy for external MCP upstreams.
//!
//! An upstream tool is advertised as `<prefix>_<tool>`. Exact-name and simple
//! `*` glob matching decide its tier, before any upstream call is made.

use crate::config::ExternalServerConfig;
use crate::mcp::distributed::PermissionTier;

/// Tool names the daemon itself registers. An external prefix must not shadow
/// one of these once it is combined with a discovered tool name.
pub const BUILTIN_TOOL_NAMES: &[&str] = &[
    "list_dir",
    "read_file",
    "write_file",
    "edit_file",
    "run_command",
    "qr_generate",
    "memory_sync",
];

/// True for a non-empty prefix made of `[a-z0-9_-]` only.
pub fn valid_slug(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Advertised name for one upstream tool.
pub fn prefixed(prefix: &str, tool: &str) -> String {
    format!("{prefix}_{tool}")
}

/// Split an advertised name back into `(prefix, tool)`.
///
/// The longest matching prefix wins, so `tim_mcp_` beats `tim_` and a tool
/// whose own name starts with another prefix is not misread.
pub fn split_prefixed<'a, 'b>(
    prefixes: &[&'a str],
    name: &'b str,
) -> Option<(&'a str, &'b str)> {
    let mut best: Option<&'a str> = None;
    for prefix in prefixes {
        if name.len() <= prefix.len() + 1 {
            continue;
        }
        let Some(rest) = name.strip_prefix(prefix) else {
            continue;
        };
        let Some(tool) = rest.strip_prefix('_') else {
            continue;
        };
        if tool.is_empty() {
            continue;
        }
        if best.is_none_or(|current| prefix.len() > current.len()) {
            best = Some(prefix);
        }
    }
    let prefix = best?;
    let tool = name.strip_prefix(prefix)?.strip_prefix('_')?;
    Some((prefix, tool))
}

/// Exact match, or a simple `*` glob (`write_*`, `*_all`, `*del*`).
pub fn matches(pattern: &str, tool: &str) -> bool {
    if pattern == tool {
        return true;
    }
    if !pattern.contains('*') {
        return false;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut rest = tool;
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if index == 0 {
            let Some(tail) = rest.strip_prefix(part) else {
                return false;
            };
            rest = tail;
        } else if index == parts.len() - 1 {
            return rest.ends_with(part) && rest.len() >= part.len();
        } else {
            let Some(at) = rest.find(part) else {
                return false;
            };
            rest = &rest[at + part.len()..];
        }
    }
    true
}

/// True when the tool is in the upstream denylist. A denied tool is never
/// advertised and is rejected before dispatch.
pub fn denied(config: &ExternalServerConfig, tool: &str) -> bool {
    config.denylist.iter().any(|pattern| matches(pattern, tool))
}

fn listed(patterns: &[String], tool: &str) -> bool {
    patterns.iter().any(|pattern| matches(pattern, tool))
}

/// Effective tier. Precedence, highest first:
/// denylist (handled by the caller) > restricted > mutating > read_only >
/// `default_tier`. An unparsable `default_tier` fails closed to `restricted`.
pub fn tier_for(config: &ExternalServerConfig, tool: &str) -> PermissionTier {
    if listed(&config.restricted_tools, tool) {
        return PermissionTier::Restricted;
    }
    if listed(&config.mutating_tools, tool) {
        return PermissionTier::Mutating;
    }
    if listed(&config.read_only_tools, tool) {
        return PermissionTier::ReadOnly;
    }
    PermissionTier::parse(&config.default_tier).unwrap_or(PermissionTier::Restricted)
}

/// True when `<prefix>_<tool>` would shadow a built-in tool name.
pub fn collides_with_builtin(prefix: &str, tool: &str, builtins: &[&str]) -> bool {
    let name = prefixed(prefix, tool);
    builtins.iter().any(|builtin| *builtin == name)
}

fn valid_transport(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "auto" | "streamable_http" | "sse"
    )
}

fn valid_tier(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "read_only" | "readonly" | "mutating" | "restricted"
    )
}

fn validate_patterns(label: &str, name: &str, patterns: &[String]) -> anyhow::Result<()> {
    for pattern in patterns {
        if pattern.trim().is_empty() {
            anyhow::bail!("mcp.external_servers '{name}' has a blank {label} pattern");
        }
    }
    Ok(())
}

/// Validate every configured upstream. Duplicate names or prefixes, a bad
/// slug, an unknown transport or tier, and a zero timeout are refused before
/// the daemon binds its port.
pub fn validate_external(configs: &[ExternalServerConfig], builtins: &[&str]) -> anyhow::Result<()> {
    let mut names = std::collections::HashSet::new();
    let mut prefixes = std::collections::HashSet::new();
    for config in configs {
        let name = config.name.trim();
        if name.is_empty() {
            anyhow::bail!("mcp.external_servers entry has an empty name");
        }
        if !names.insert(name.to_string()) {
            anyhow::bail!("mcp.external_servers has a duplicate name '{name}'");
        }
        let prefix = config.prefix.trim();
        if !valid_slug(prefix) {
            anyhow::bail!(
                "mcp.external_servers '{name}' has invalid prefix '{}'; use [a-z0-9_-]+",
                config.prefix
            );
        }
        if !prefixes.insert(prefix.to_string()) {
            anyhow::bail!("mcp.external_servers has a duplicate prefix '{prefix}'");
        }
        if config.url.trim().is_empty() {
            anyhow::bail!("mcp.external_servers '{name}' has an empty url");
        }
        if !valid_transport(&config.transport) {
            anyhow::bail!(
                "mcp.external_servers '{name}' has invalid transport '{}'; use auto, streamable_http or sse",
                config.transport
            );
        }
        if !valid_tier(&config.default_tier) {
            anyhow::bail!(
                "mcp.external_servers '{name}' has invalid default_tier '{}'",
                config.default_tier
            );
        }
        if config.timeout_secs == 0 {
            anyhow::bail!("mcp.external_servers '{name}' timeout_secs must be > 0");
        }
        if config.catalog_ttl_secs == 0 {
            anyhow::bail!("mcp.external_servers '{name}' catalog_ttl_secs must be > 0");
        }
        validate_patterns("read_only_tools", name, &config.read_only_tools)?;
        validate_patterns("mutating_tools", name, &config.mutating_tools)?;
        validate_patterns("restricted_tools", name, &config.restricted_tools)?;
        validate_patterns("denylist", name, &config.denylist)?;
        for tool in config
            .read_only_tools
            .iter()
            .chain(&config.mutating_tools)
            .chain(&config.restricted_tools)
            .chain(&config.denylist)
        {
            if !tool.contains('*') && collides_with_builtin(prefix, tool, builtins) {
                anyhow::bail!(
                    "mcp.external_servers '{name}' tool '{tool}' collides with built-in tool '{}'",
                    prefixed(prefix, tool)
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ExternalServerConfig {
        ExternalServerConfig {
            name: "tim-mcp-bridge".into(),
            enabled: true,
            prefix: "tim".into(),
            transport: "auto".into(),
            url: "http://127.0.0.1:8765/mcp".into(),
            default_tier: "mutating".into(),
            read_only_tools: Vec::new(),
            mutating_tools: Vec::new(),
            restricted_tools: Vec::new(),
            denylist: Vec::new(),
            timeout_secs: 30,
            catalog_ttl_secs: 60,
            auth_token_env: None,
            headers: Default::default(),
        }
    }

    #[test]
    fn slugs_and_prefixing_are_strict() {
        assert!(valid_slug("tim"));
        assert!(valid_slug("tim-mcp_2"));
        assert!(!valid_slug("Tim"));
        assert!(!valid_slug("tim mcp"));
        assert!(!valid_slug(""));
        assert_eq!(prefixed("tim", "read_file"), "tim_read_file");
    }

    #[test]
    fn split_prefixed_uses_the_longest_prefix() {
        let prefixes = ["tim", "tim_mcp"];
        assert_eq!(
            split_prefixed(&prefixes, "tim_mcp_list"),
            Some(("tim_mcp", "list"))
        );
        assert_eq!(
            split_prefixed(&prefixes, "tim_search"),
            Some(("tim", "search"))
        );
        assert_eq!(split_prefixed(&prefixes, "time_search"), None);
        assert_eq!(split_prefixed(&prefixes, "tim_"), None);
        assert_eq!(split_prefixed(&prefixes, "other_tool"), None);
    }

    #[test]
    fn globs_match_names_and_wildcards() {
        assert!(matches("write_file", "write_file"));
        assert!(!matches("write_file", "write_files"));
        assert!(matches("write_*", "write_file"));
        assert!(!matches("write_*", "read_file"));
        assert!(matches("*_all", "run_all"));
        assert!(!matches("*_all", "run_all_now"));
        assert!(matches("*del*", "model_delete"));
        assert!(matches("*", "anything"));
        assert!(!matches("tim_*", "other_tool"));
    }

    #[test]
    fn tier_precedence_is_deny_then_restricted_then_mutating_then_read_only() {
        let mut cfg = config();
        cfg.default_tier = "read_only".into();
        assert_eq!(tier_for(&cfg, "list"), PermissionTier::ReadOnly);

        cfg.read_only_tools = vec!["search_*".into()];
        cfg.mutating_tools = vec!["search_deep".into()];
        cfg.restricted_tools = vec!["search_deep_admin".into()];
        cfg.denylist = vec!["search_secret".into()];

        assert_eq!(tier_for(&cfg, "search_basic"), PermissionTier::ReadOnly);
        assert_eq!(tier_for(&cfg, "search_deep"), PermissionTier::Mutating);
        assert_eq!(
            tier_for(&cfg, "search_deep_admin"),
            PermissionTier::Restricted
        );
        assert!(denied(&cfg, "search_secret"));
        assert!(!denied(&cfg, "search_deep"));
    }

    #[test]
    fn default_tier_fails_closed() {
        let mut cfg = config();
        cfg.default_tier = "nonsense".into();
        assert_eq!(tier_for(&cfg, "anything"), PermissionTier::Restricted);
        assert!(validate_external(&[cfg], BUILTIN_TOOL_NAMES).is_err());
    }

    #[test]
    fn validation_rejects_duplicates_and_bad_shapes() {
        let ok = config();
        assert!(validate_external(std::slice::from_ref(&ok), BUILTIN_TOOL_NAMES).is_ok());

        let mut duplicate_name = ok.clone();
        duplicate_name.prefix = "tim2".into();
        assert!(validate_external(&[ok.clone(), duplicate_name], BUILTIN_TOOL_NAMES).is_err());

        let mut duplicate_prefix = ok.clone();
        duplicate_prefix.name = "second".into();
        assert!(validate_external(&[ok.clone(), duplicate_prefix], BUILTIN_TOOL_NAMES).is_err());

        let mut bad_slug = ok.clone();
        bad_slug.prefix = "Tim!".into();
        assert!(validate_external(&[bad_slug], BUILTIN_TOOL_NAMES).is_err());

        let mut bad_transport = ok.clone();
        bad_transport.transport = "carrier-pigeon".into();
        assert!(validate_external(&[bad_transport], BUILTIN_TOOL_NAMES).is_err());

        let mut blank_pattern = ok.clone();
        blank_pattern.denylist = vec![" ".into()];
        assert!(validate_external(&[blank_pattern], BUILTIN_TOOL_NAMES).is_err());

        let mut zero_timeout = ok;
        zero_timeout.timeout_secs = 0;
        assert!(validate_external(&[zero_timeout], BUILTIN_TOOL_NAMES).is_err());
    }

    #[test]
    fn a_listed_tool_that_shadows_a_builtin_name_is_refused() {
        let mut cfg = config();
        cfg.prefix = "read".into();
        cfg.read_only_tools = vec!["file".into()];
        assert!(collides_with_builtin("read", "file", BUILTIN_TOOL_NAMES));
        assert!(validate_external(&[cfg.clone()], BUILTIN_TOOL_NAMES).is_err());
        cfg.read_only_tools = vec!["folder".into()];
        assert!(validate_external(&[cfg], BUILTIN_TOOL_NAMES).is_ok());
    }
}
