use lm_swarm_daemon::tools::qr;

#[test]
fn qr_png() {
    let png = qr::generate_png("https://example.com", 256, qrcode::EcLevel::M).unwrap();
    assert!(png.starts_with(&[0x89,0x50,0x4E,0x47]));
    assert!(png.len() > 100);
}

#[test]
fn registry_crud() {
    use lm_swarm_daemon::tools::registry::{Tool, ToolRegistry};
    use serde_json::json;
    let r = ToolRegistry::new();
    r.register(Tool { id:"qr".into(), name:"qr".into(), description:"gen".into(), parameters:json!({}), timeout_secs:10, permissions:vec![], available:true, safety: lm_swarm_daemon::tools::registry::ToolSafety::LowRisk, location:"local".into() }).unwrap();
    assert!(r.get("qr").is_some());
    assert_eq!(r.list().len(), 1);
    assert!(r.remove("qr"));
    assert!(r.get("qr").is_none());
}

#[test]
fn agent_delegation_limit() {
    use lm_swarm_daemon::agents::AgentOrchestrator;
    let o = AgentOrchestrator::new(2);
    assert!(o.delegate(0).is_ok());
    assert!(o.delegate(1).is_ok());
    assert!(o.delegate(2).is_err());
}

#[test]
fn mcp_registry() {
    use lm_swarm_daemon::mcp::{McpRegistry, McpServer};
    let r = McpRegistry::new();
    r.register(McpServer { name:"s".into(), url:"http://x".into(), healthy:false });
    r.set_health("s", true);
    assert!(r.list()[0].healthy);
}
