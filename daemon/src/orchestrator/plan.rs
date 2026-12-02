//! Task classification, context selection, and DAG blueprints.
//!
//! The blueprint uses only the roles the task needs. Planning itself does not call a model.

use crate::config::OrchestratorMode;
use crate::orchestrator::types::{AgentRole, Class, JudgeKind, NodeSpec, Risk, TaskKind};
use std::collections::BTreeMap;

const BLOCKED_KEYS: &[&str] = &[
    "__proto__",
    "constructor",
    "prototype",
    "__defineGetter__",
    "__defineSetter__",
    "__lookupGetter__",
    "__lookupSetter__",
];

pub fn classify(prompt: &str) -> Class {
    let lower = prompt.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    let risk = if has(&["rm -rf", "delete all", "drop table", "disable auth", "exfiltrate", "credential dump"]) {
        Risk::Destructive
    } else if has(&["security", "vulnerab", "exploit", "password", "privilege"]) {
        Risk::High
    } else if has(&["implement", "refactor", "architect", "migrate", "redesign"]) {
        Risk::Medium
    } else {
        Risk::Low
    };
    let kind = if has(&["security review", "vulnerab", "exploit"]) {
        TaskKind::Security
    } else if has(&["architect", "design a", "redesign"]) {
        TaskKind::Architecture
    } else if has(&["summar"]) {
        TaskKind::Summary
    } else if has(&["research", "compare "]) {
        TaskKind::Research
    } else if has(&["write tests", "add tests", "unit test"]) {
        TaskKind::Testing
    } else if has(&["code", "function", "implement", "refactor", "bug", "compile"]) {
        TaskKind::Code
    } else {
        TaskKind::General
    };
    let complex = prompt.chars().count() > 280
        || matches!(kind, TaskKind::Code | TaskKind::Architecture | TaskKind::Research | TaskKind::Security | TaskKind::Testing)
        || risk >= Risk::High;
    let artifact = if has(&["qr code", "qr-code", "qrcode", " make a qr", "generate a qr", "qr "]) || lower.contains("qr") {
        Some(crate::orchestrator::types::ArtifactKind::Qr)
    } else if has(&["write a file", "create a file", "save a file", "write the file"]) {
        Some(crate::orchestrator::types::ArtifactKind::File)
    } else {
        None
    };
    Class { kind, risk, complex, artifact }
}

/// Least expensive path. Simple automatic requests stay on the existing gateway, including streaming.
pub fn prefers_direct(mode: OrchestratorMode, class: &Class) -> bool {
    match mode {
        OrchestratorMode::Direct => true,
        OrchestratorMode::Automatic => !class.complex && class.risk <= Risk::Low,
        OrchestratorMode::ResourceSaver => class.risk < Risk::High && class.kind == TaskKind::General,
        OrchestratorMode::Swarm | OrchestratorMode::Consensus => false,
    }
}

pub fn blueprint(mode: OrchestratorMode, class: &Class, max_depth: u32) -> Vec<NodeSpec> {
    let mut nodes = Vec::new();
    let push = |nodes: &mut Vec<NodeSpec>, id: &str, role: AgentRole, depends: &[&str], depth: u32, judge: Option<JudgeKind>| {
        if depth > max_depth {
            return;
        }
        nodes.push(NodeSpec {
            id: id.to_string(),
            role,
            depends_on: depends.iter().map(|item| (*item).to_string()).collect(),
            depth,
            judge,
        });
    };
    let judges = mode == OrchestratorMode::Consensus || class.risk >= Risk::High || mode == OrchestratorMode::Swarm && class.risk >= Risk::Medium;
    match class.kind {
        TaskKind::Research if mode != OrchestratorMode::ResourceSaver => {
            push(&mut nodes, "research", AgentRole::Research, &[], 1, None);
            push(&mut nodes, "analyst", AgentRole::Analyst, &[], 1, None);
            let judged = judges && push_judges(&mut nodes, &["research", "analyst"], 2, max_depth);
            let depends: Vec<&str> = if judged {
                vec!["judge-correctness", "judge-security", "judge-architecture"]
            } else {
                vec!["research", "analyst"]
            };
            push(&mut nodes, "synthesizer", AgentRole::Synthesizer, &depends, if judged { 3 } else { 2 }, None);
        }
        TaskKind::Architecture => {
            push(&mut nodes, "architect", AgentRole::Architect, &[], 1, None);
            push(&mut nodes, "security", AgentRole::Security, &["architect"], 2, None);
            if (judges || class.risk >= Risk::Medium) && push_judges(&mut nodes, &["security"], 2, max_depth) {
                push(&mut nodes, "synthesizer", AgentRole::Synthesizer, &["judge-correctness", "judge-security", "judge-architecture"], 3, None);
            } else {
                push(&mut nodes, "synthesizer", AgentRole::Synthesizer, &["security"], 3, None);
            }
        }
        TaskKind::Code | TaskKind::Testing | TaskKind::Security if mode == OrchestratorMode::Swarm => {
            push(&mut nodes, "planner", AgentRole::Planner, &[], 1, None);
            push(&mut nodes, "architect", AgentRole::Architect, &["planner"], 2, None);
            push(&mut nodes, "coder", AgentRole::Coder, &["architect"], 3, None);
            push(&mut nodes, "research", AgentRole::Research, &["architect"], 3, None);
            if max_depth >= 4 {
                // Depth cap drops the deeper branch rather than growing the graph without a bound.
            }
            push(&mut nodes, "tester", AgentRole::Testing, &["coder"], 3, None);
            push(&mut nodes, "security", AgentRole::Security, &["tester"], 3, None);
            if judges && push_judges(&mut nodes, &["security"], 3, max_depth) {
                push(&mut nodes, "synthesizer", AgentRole::Synthesizer, &["judge-correctness", "judge-security", "judge-architecture"], 3, None);
            } else {
                push(&mut nodes, "synthesizer", AgentRole::Synthesizer, &["security"], 3, None);
            }
        }
        TaskKind::Code | TaskKind::Testing | TaskKind::Security => {
            let worker = if class.kind == TaskKind::Testing { AgentRole::Testing } else if class.kind == TaskKind::Security { AgentRole::Security } else { AgentRole::Coder };
            let worker_id = worker.as_str();
            push(&mut nodes, worker_id, worker, &[], 1, None);
            if class.kind == TaskKind::Code && mode != OrchestratorMode::ResourceSaver {
                push(&mut nodes, "tester", AgentRole::Testing, &[worker_id], 2, None);
            }
            let tail = if nodes.iter().any(|node| node.id == "tester") { "tester" } else { worker_id };
            if (judges || class.risk >= Risk::High) && push_judges(&mut nodes, &[tail], 2, max_depth) {
                push(&mut nodes, "synthesizer", AgentRole::Synthesizer, &["judge-correctness", "judge-security", "judge-architecture"], 3, None);
            } else {
                push(&mut nodes, "synthesizer", AgentRole::Synthesizer, &[tail], 2, None);
            }
        }
        TaskKind::Research => {
            push(&mut nodes, "research", AgentRole::Research, &[], 1, None);
            push(&mut nodes, "synthesizer", AgentRole::Synthesizer, &["research"], 2, None);
        }
        TaskKind::Summary | TaskKind::General => {
            push(&mut nodes, "synthesizer", AgentRole::Synthesizer, &[], 1, None);
            if judges {
                // A single reply still gets judges when the caller asked for consensus or the risk is high.
                nodes.clear();
                push(&mut nodes, "synthesizer", AgentRole::Synthesizer, &[], 1, None);
                if push_judges(&mut nodes, &["synthesizer"], 2, max_depth) {
                    push(&mut nodes, "consensus-note", AgentRole::Supervisor, &["judge-correctness", "judge-security", "judge-architecture"], 3, None);
                }
            }
        }
    }
    if nodes.is_empty() {
        push(&mut nodes, "synthesizer", AgentRole::Synthesizer, &[], 1, None);
    }
    nodes
}

fn push_judges(nodes: &mut Vec<NodeSpec>, depends: &[&str], depth: u32, max_depth: u32) -> bool {
    if depth > max_depth {
        return false;
    }
    let depends: Vec<String> = depends.iter().map(|item| (*item).to_string()).collect();
    for (id, kind) in [
        ("judge-correctness", JudgeKind::Correctness),
        ("judge-security", JudgeKind::Security),
        ("judge-architecture", JudgeKind::Architecture),
        ("judge-quality", JudgeKind::Quality),
    ] {
        nodes.push(NodeSpec {
            id: id.to_string(),
            role: if kind == JudgeKind::Security { AgentRole::Security } else { AgentRole::Judge },
            depends_on: depends.clone(),
            depth,
            judge: Some(kind),
        });
    }
    true
}

/// Keep the original task. Fill the remaining budget with the newest artifacts first.
pub fn assemble_context(task: &str, artifacts: &[(String, String)], max_chars: usize) -> String {
    let max_chars = max_chars.max(64);
    let task_text: String = task.chars().take(max_chars / 2).collect();
    let mut header = format!("TASK:\n{task_text}\n");
    if header.chars().count() > max_chars {
        header = header.chars().take(max_chars).collect();
        return header;
    }
    let mut used = header.chars().count();
    let mut chosen = Vec::new();
    for (name, text) in artifacts.iter().rev() {
        let block = format!("\n## {name}\n{text}\n");
        let len = block.chars().count();
        if used + len > max_chars {
            let room = max_chars.saturating_sub(used).saturating_sub(name.chars().count() + 8);
            if room < 32 {
                continue;
            }
            let clipped: String = text.chars().take(room).collect();
            chosen.push(format!("\n## {name}\n{clipped}\n"));
            break;
        }
        used += len;
        chosen.push(block);
    }
    chosen.reverse();
    let mut out = header;
    for block in chosen {
        out.push_str(&block);
    }
    out
}

/// One-pass `{{key}}` substitution. Blocked keys are ignored. Values are not rendered again.
pub fn render_template(template: &str, vars: &BTreeMap<String, String>) -> String {
    let mut keys: Vec<&str> = vars.keys().map(String::as_str).filter(|key| !BLOCKED_KEYS.contains(key)).collect();
    keys.sort_by_key(|key| std::cmp::Reverse(key.len()));
    let mut rendered = template.to_string();
    for key in keys {
        let safe = vars[key].replace('{', "{{").replace('}', "}}");
        rendered = rendered.replace(&format!("{{{{{key}}}}}"), &safe);
    }
    rendered
}

pub fn role_prompt(role: AgentRole, judge: Option<JudgeKind>) -> String {
    if let Some(kind) = judge {
        return crate::orchestrator::consensus::judge_instructions(kind).to_string();
    }
    match role {
        AgentRole::Planner => "Break the task into the smallest useful steps. Do not write the final implementation.".into(),
        AgentRole::Architect => "Describe the design that fits the existing system. Keep it concrete.".into(),
        AgentRole::Coder => "Produce the implementation for the task. When the task needs a file, image, command, or QR code, call a tool and wait for its result. Do not claim the action succeeded unless that result says it did.".into(),
        AgentRole::Research => "Collect the relevant facts for the task. Cite uncertainty.".into(),
        AgentRole::Analyst => "Compare the options and state the tradeoffs.".into(),
        AgentRole::Security => "Review the material for unsafe operations and security impact.".into(),
        AgentRole::Debugging => "Find the failure and the smallest fix.".into(),
        AgentRole::Testing => "Check the result with tools when a file, image, or command is required. A prose claim is not a passing test.".into(),
        AgentRole::Documentation => "Write the operator-facing notes for the result.".into(),
        AgentRole::Judge => "Evaluate the material. Use VERDICT, CONFIDENCE, FINDING, EVIDENCE, RISK, and CORRECTION.".into(),
        AgentRole::Synthesizer => "Combine the completed work into one result. Preserve disagreements instead of hiding them.".into(),
        AgentRole::Supervisor => "State the consensus outcome and any unresolved concern in a few sentences.".into(),
    }
}

pub fn waves(nodes: &[NodeSpec]) -> Result<Vec<Vec<String>>, String> {
    let mut pending: BTreeMap<&str, usize> = nodes.iter().map(|node| (node.id.as_str(), node.depends_on.len())).collect();
    let mut produced = Vec::new();
    let mut done = std::collections::HashSet::new();
    while !pending.is_empty() {
        let ready: Vec<String> = pending
            .iter()
            .filter(|(_, indegree)| **indegree == 0)
            .map(|(id, _)| (*id).to_string())
            .collect();
        if ready.is_empty() {
            return Err("workflow graph has a cycle".into());
        }
        for id in &ready {
            pending.remove(id.as_str());
            done.insert(id.clone());
        }
        for node in nodes {
            if pending.contains_key(node.id.as_str()) {
                let remaining = node.depends_on.iter().filter(|dep| !done.contains(*dep)).count();
                pending.insert(node.id.as_str(), remaining);
            }
        }
        produced.push(ready);
    }
    Ok(produced)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_greeting_stays_direct_in_automatic_mode() {
        let class = classify("hello");
        assert!(prefers_direct(OrchestratorMode::Automatic, &class));
        assert!(!class.complex);
    }

    #[test]
    fn an_implementation_request_builds_a_coder_and_not_every_role() {
        let class = classify("Implement a bounded queue for the gateway");
        assert!(!prefers_direct(OrchestratorMode::Automatic, &class));
        let nodes = blueprint(OrchestratorMode::Automatic, &class, 3);
        let ids: Vec<_> = nodes.iter().map(|node| node.id.as_str()).collect();
        assert!(ids.contains(&"coder"));
        assert!(ids.contains(&"tester"));
        assert!(!ids.contains(&"documentation"));
        assert!(waves(&nodes).is_ok());
    }

    #[test]
    fn swarm_code_runs_research_beside_the_coder() {
        let class = classify("Implement a rate limiter and review the design");
        let nodes = blueprint(OrchestratorMode::Swarm, &class, 3);
        let coder = nodes.iter().find(|node| node.id == "coder").unwrap();
        let research = nodes.iter().find(|node| node.id == "research").unwrap();
        assert_eq!(coder.depends_on, research.depends_on);
        assert!(waves(&nodes).unwrap().iter().any(|wave| wave.contains(&"coder".into()) && wave.contains(&"research".into())));
    }

    #[test]
    fn depth_limit_drops_judges_instead_of_growing_forever() {
        let class = classify("security review this authentication change");
        let nodes = blueprint(OrchestratorMode::Consensus, &class, 1);
        assert!(nodes.iter().all(|node| node.depth <= 1));
        assert!(nodes.iter().all(|node| node.judge.is_none()));
    }

    #[test]
    fn template_blocks_pollution_keys_and_does_not_rerender_values() {
        let mut vars = BTreeMap::new();
        vars.insert("name".into(), "Ada".into());
        vars.insert("__proto__".into(), "polluted".into());
        vars.insert("note".into(), "{{name}}".into());
        let rendered = render_template("{{name}} {{__proto__}} {{note}}", &vars);
        assert_eq!(rendered, "Ada {{__proto__}} {{{{name}}}}");
    }

    #[test]
    fn context_keeps_the_task_and_truncates_old_artifacts() {
        let artifacts = vec![("old".into(), "x".repeat(500)), ("new".into(), "visible".into())];
        let text = assemble_context("do the thing", &artifacts, 80);
        assert!(text.contains("do the thing"));
        assert!(text.contains("visible"));
    }
}
