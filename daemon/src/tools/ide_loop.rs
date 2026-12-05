//! Closed-loop controls for the IDE agent: mode gates, repeat detection,
//! and the verify/fix budget. The model loop in `agent` calls these directly.

use super::sandbox::{self, SandboxPolicy};
use serde_json::{json, Value};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum IdeMode {
    #[default]
    Legacy,
    Ask,
    Plan,
    Agent,
}

impl IdeMode {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "" | "legacy" => Ok(Self::Legacy),
            "ask" => Ok(Self::Ask),
            "plan" => Ok(Self::Plan),
            "agent" => Ok(Self::Agent),
            other => Err(format!("unknown ide mode `{other}`")),
        }
    }
}

const READ_ONLY: &[&str] = &["list_files", "search_code", "read_file", "list_dir"];

pub fn tool_visible(mode: IdeMode, name: &str) -> bool {
    match mode {
        IdeMode::Legacy | IdeMode::Agent => true,
        IdeMode::Ask | IdeMode::Plan => READ_ONLY.contains(&name),
    }
}

pub fn is_mutation(name: &str) -> bool {
    matches!(name, "write_file" | "edit_file" | "delete_file" | "run_command" | "qr_generate")
}

pub fn authorize(mode: IdeMode, name: &str) -> Result<(), String> {
    if tool_visible(mode, name) {
        Ok(())
    } else {
        Err(format!("`{name}` is blocked in {} mode", mode_name(mode)))
    }
}

pub fn mode_name(mode: IdeMode) -> &'static str {
    match mode {
        IdeMode::Legacy => "legacy",
        IdeMode::Ask => "ask",
        IdeMode::Plan => "plan",
        IdeMode::Agent => "agent",
    }
}

pub fn mode_instructions(mode: IdeMode) -> String {
    match mode {
        IdeMode::Legacy => String::new(),
        IdeMode::Ask => "\n\nIDE MODE ask: read-only. Use list_files, search_code, and read_file. Do not edit files or run commands.\n".into(),
        IdeMode::Plan => "\n\nIDE MODE plan: inspect the workspace with read-only tools, then stop. Reply with one JSON object {\"stack\":\"...\",\"create\":[],\"modify\":[],\"verify\":\"cargo check\",\"steps\":[]} and do not edit files.\n".into(),
        IdeMode::Agent => "\n\nIDE MODE agent: plan briefly, edit with search_block/replace_block, then run the verification command. Do not repeat a failing tool call with the same arguments.\n".into(),
    }
}

#[derive(Clone, Debug, Default)]
pub struct LoopGuard {
    last: Option<String>,
    consecutive: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoopAction {
    Continue,
    Halt,
}

impl LoopGuard {
    /// Halt when the same failing call is repeated with identical arguments.
    pub fn observe(&mut self, name: &str, arguments: &str, ok: bool) -> LoopAction {
        if ok {
            self.last = None;
            self.consecutive = 0;
            return LoopAction::Continue;
        }
        let key = format!("{name}\n{arguments}");
        if self.last.as_deref() == Some(key.as_str()) {
            self.consecutive += 1;
        } else {
            self.last = Some(key);
            self.consecutive = 1;
        }
        if self.consecutive >= 2 { LoopAction::Halt } else { LoopAction::Continue }
    }
}

pub fn parse_plan(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    let json_text = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|rest| rest.strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);
    let value: Value = serde_json::from_str(json_text).ok()?;
    let obj = value.as_object()?;
    if !obj.contains_key("steps") && !obj.contains_key("verify") {
        return None;
    }
    Some(value)
}

pub fn detect_verify(root: &Path) -> Option<String> {
    if root.join("Cargo.toml").is_file() {
        return Some("cargo check --offline".into());
    }
    if root.join("package.json").is_file() {
        let text = std::fs::read_to_string(root.join("package.json")).unwrap_or_default();
        if text.contains("\"build\"") {
            return Some("npm run build".into());
        }
        if root.join("tsconfig.json").is_file() {
            return Some("npx tsc --noEmit".into());
        }
    }
    if root.join("pytest.ini").is_file() || root.join("pyproject.toml").is_file() {
        return Some("pytest -q".into());
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishDecision {
    Accept,
    Repair,
    Stopped,
}

/// Run the workspace verify command. `repairs` counts completed fix cycles.
/// A non-zero exit requests another fix until three cycles are spent.
pub async fn finish_gate(
    mode: IdeMode,
    mutated: bool,
    repairs: &mut u8,
    workspace: &Path,
    policy: &SandboxPolicy,
    verify_cmd: &mut Option<String>,
) -> (FinishDecision, String) {
    if mode != IdeMode::Agent || !mutated {
        return (FinishDecision::Accept, String::new());
    }
    if verify_cmd.is_none() {
        *verify_cmd = detect_verify(workspace);
    }
    let Some(cmd) = verify_cmd.clone() else {
        return (FinishDecision::Accept, String::new());
    };
    if *repairs >= 3 {
        return (FinishDecision::Stopped, format!("verification still failing after 3 fix cycles: {cmd}"));
    }
    let report = match sandbox::run_command_json(policy, &cmd, None, Some(std::time::Duration::from_secs(120))).await {
        Ok(report) => report,
        Err(message) => {
            return (FinishDecision::Stopped, message);
        }
    };
    let ok = report.exit_code == 0 && !report.timed_out;
    let detail = if report.stderr_tail.is_empty() { report.stdout_tail } else { report.stderr_tail };
    if ok {
        (FinishDecision::Accept, format!("verify {cmd} passed"))
    } else {
        *repairs += 1;
        let message = format!(
            "VERIFICATION FAILED ({}/3) `{cmd}` exit {}.\n{}\nFix the errors with edit_file, then finish again.",
            *repairs, report.exit_code, detail
        );
        if *repairs >= 3 {
            (FinishDecision::Stopped, message)
        } else {
            (FinishDecision::Repair, message)
        }
    }
}

pub fn plan_event(plan: &Value) -> Value {
    json!({
        "type": "plan_ready",
        "plan": plan,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::sandbox::SandboxPolicy;
    use std::time::Duration;

    #[test]
    fn ask_blocks_writes_and_plan_parses() {
        assert!(authorize(IdeMode::Ask, "read_file").is_ok());
        assert!(authorize(IdeMode::Ask, "write_file").unwrap_err().contains("ask"));
        assert!(authorize(IdeMode::Ask, "run_command").is_err());
        assert!(authorize(IdeMode::Plan, "edit_file").is_err());
        assert!(authorize(IdeMode::Agent, "edit_file").is_ok());
        let plan = parse_plan(r#"{"stack":"vite","create":["src/App.tsx"],"modify":[],"verify":"npm run build","steps":["scaffold"]}"#).unwrap();
        assert_eq!(plan["verify"], "npm run build");
        assert!(parse_plan("just a sentence").is_none());
    }

    #[test]
    fn loop_guard_halts_on_the_second_identical_failure() {
        let mut guard = LoopGuard::default();
        assert_eq!(guard.observe("edit_file", "{\"path\":\"a\"}", false), LoopAction::Continue);
        assert_eq!(guard.observe("edit_file", "{\"path\":\"a\"}", false), LoopAction::Halt);
        let mut fresh = LoopGuard::default();
        assert_eq!(fresh.observe("edit_file", "{\"path\":\"a\"}", false), LoopAction::Continue);
        assert_eq!(fresh.observe("edit_file", "{\"path\":\"a\"}", true), LoopAction::Continue);
        assert_eq!(fresh.observe("edit_file", "{\"path\":\"a\"}", false), LoopAction::Continue);
    }

    #[test]
    fn detect_verify_matches_the_workspace_stack() {
        let dir = tempfile::tempdir().unwrap();
        assert!(detect_verify(dir.path()).is_none());
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        assert_eq!(detect_verify(dir.path()).as_deref(), Some("cargo check --offline"));
        let web = tempfile::tempdir().unwrap();
        std::fs::write(web.path().join("package.json"), "{\"scripts\":{\"build\":\"vite build\"}}").unwrap();
        assert_eq!(detect_verify(web.path()).as_deref(), Some("npm run build"));
    }

    #[tokio::test]
    async fn verification_failure_requests_a_fix_then_stops_after_three() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy {
            root: dir.path().to_path_buf(),
            denied: vec![],
            command_timeout: Duration::from_secs(10),
            max_output: 8000,
            max_write: 8000,
            bwrap: false,
            allow_host_shell: true,
        };
        let mut repairs = 0u8;
        let mut cmd = Some("false".into());
        let (step, message) = finish_gate(IdeMode::Agent, true, &mut repairs, dir.path(), &policy, &mut cmd).await;
        assert_eq!(step, FinishDecision::Repair);
        assert!(message.contains("VERIFICATION FAILED"), "{message}");
        assert_eq!(repairs, 1);
        let (step, _) = finish_gate(IdeMode::Agent, true, &mut repairs, dir.path(), &policy, &mut cmd).await;
        assert_eq!(step, FinishDecision::Repair);
        let (step, message) = finish_gate(IdeMode::Agent, true, &mut repairs, dir.path(), &policy, &mut cmd).await;
        assert_eq!(step, FinishDecision::Stopped, "{message}");
        assert!(message.contains("3"), "{message}");
    }
}
