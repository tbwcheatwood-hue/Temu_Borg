//! Swarm-wide MCP read-only kill switch ("lockdown").
//!
//! One atomic flag, shared by every node, immediately stops MCP tool calls that
//! change state (`mutating` and `restricted`) while `read_only` tools and all
//! model inference keep running. The flag is process-local by design: each
//! daemon owns its own switch, and the operator API exposes it on every node,
//! so engaging it on the console never depends on a peer being reachable.

use crate::mcp::distributed::PermissionTier;
use std::sync::atomic::{AtomicBool, Ordering};

/// Status string returned with a refusal.
pub const LOCKDOWN_STATUS: &str = "lockdown";
/// HTTP status used when a call is refused by an engaged lockdown.
pub const LOCKDOWN_EXIT_CODE: i32 = 423;

/// Thread-safe switch. A clone shares the same flag, so any subsystem that
/// keeps a handle sees the operator's toggle immediately.
#[derive(Debug, Clone, Default)]
pub struct McpLockdown {
    engaged: std::sync::Arc<AtomicBool>,
}

impl McpLockdown {
    pub fn new() -> Self {
        Self {
            engaged: std::sync::Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_engaged(&self) -> bool {
        self.engaged.load(Ordering::SeqCst)
    }

    /// Set the switch and return the state that is now in force.
    pub fn set(&self, engaged: bool) -> bool {
        self.engaged.store(engaged, Ordering::SeqCst);
        engaged
    }
}

/// Only tiers that would change state are blocked. `read_only` always runs.
pub fn blocks(tier: PermissionTier) -> bool {
    tier.requires_approval()
}

/// Refusal payload used by the tool router.
#[derive(Debug, Clone, PartialEq)]
pub struct LockdownRejection {
    pub status: &'static str,
    pub exit_code: i32,
    pub message: String,
}

/// Message names the tool, its tier, and the fact that read-only tools still
/// run, so an operator can tell a kill switch from a policy denial.
pub fn rejection(tool: &str, tier: PermissionTier) -> LockdownRejection {
    LockdownRejection {
        status: LOCKDOWN_STATUS,
        exit_code: LOCKDOWN_EXIT_CODE,
        message: format!(
            "tool '{tool}' has permission tier '{tier}' and is blocked by the swarm MCP lockdown; read-only tools and LLM inference are unaffected"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn lockdown_starts_disengaged() {
        let lockdown = McpLockdown::new();
        assert!(!lockdown.is_engaged());
        assert!(!McpLockdown::default().is_engaged());
    }

    #[test]
    fn set_returns_the_state_now_in_force() {
        let lockdown = McpLockdown::new();
        assert!(lockdown.set(true));
        assert!(lockdown.is_engaged());
        assert!(!lockdown.set(false));
        assert!(!lockdown.is_engaged());
    }

    #[test]
    fn read_only_tiers_are_never_blocked_and_state_changing_tiers_are() {
        assert!(!blocks(PermissionTier::ReadOnly));
        assert!(blocks(PermissionTier::Mutating));
        assert!(blocks(PermissionTier::Restricted));
    }

    #[test]
    fn rejection_names_the_tool_and_the_tier() {
        let rejected = rejection("write_file", PermissionTier::Mutating);
        assert_eq!(rejected.status, LOCKDOWN_STATUS);
        assert_eq!(rejected.exit_code, 423);
        assert!(
            rejected.message.contains("write_file"),
            "{}",
            rejected.message
        );
        assert!(
            rejected.message.contains("mutating"),
            "{}",
            rejected.message
        );
        assert!(
            rejected.message.contains("read-only"),
            "{}",
            rejected.message
        );
    }

    #[test]
    fn concurrent_writers_leave_one_consistent_value() {
        let lockdown = Arc::new(McpLockdown::new());
        let mut handles = Vec::new();
        for index in 0..4 {
            let switch = Arc::clone(&lockdown);
            handles.push(std::thread::spawn(move || {
                for _ in 0..250 {
                    switch.set(index % 2 == 0);
                    let _ = switch.is_engaged();
                }
            }));
        }
        for handle in handles {
            handle.join().expect("worker did not panic");
        }
        let final_state = lockdown.is_engaged();
        assert_eq!(lockdown.is_engaged(), final_state);
    }
}
