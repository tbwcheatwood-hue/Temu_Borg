//! Daemon-enforced execution approval gate for mutating and destructive agent tools.
//!
//! Protected tool calls (shell execution, file writes/edits, high-risk/destructive
//! or mutating MCP tools) pause inside the daemon until the owning client session
//! explicitly approves or denies them, or until the approval timeout expires
//! (fail-closed).

use crate::mcp::distributed::{infer_permission_tier, PermissionTier};
use crate::tools::registry::ToolSafety;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;

pub const DEFAULT_APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_HISTORY_IDS: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approved,
    Denied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalOutcome {
    Approved,
    Denied,
    TimedOut,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalError {
    NotFound,
    Expired,
    AlreadyResolved,
    UnauthorizedSession,
}

impl std::fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("approval request not found"),
            Self::Expired => f.write_str("approval request expired"),
            Self::AlreadyResolved => f.write_str("approval request already resolved"),
            Self::UnauthorizedSession => {
                f.write_str("session is not authorized to resolve this approval request")
            }
        }
    }
}

struct PendingEntry {
    session_id: String,
    execution_id: String,
    tool_name: String,
    arguments_hash: String,
    permission_tier: PermissionTier,
    expires_at: Instant,
    tx: oneshot::Sender<ApprovalDecision>,
}

#[derive(Default)]
struct GateInner {
    pending: HashMap<String, PendingEntry>,
    resolved_order: VecDeque<String>,
    resolved_ids: HashSet<String>,
    expired_order: VecDeque<String>,
    expired_ids: HashSet<String>,
}

impl GateInner {
    fn record_resolved(&mut self, id: String) {
        if self.resolved_ids.insert(id.clone()) {
            self.resolved_order.push_back(id);
            while self.resolved_order.len() > MAX_HISTORY_IDS {
                if let Some(old) = self.resolved_order.pop_front() {
                    self.resolved_ids.remove(&old);
                }
            }
        }
    }

    fn record_expired(&mut self, id: String) {
        if self.expired_ids.insert(id.clone()) {
            self.expired_order.push_back(id);
            while self.expired_order.len() > MAX_HISTORY_IDS {
                if let Some(old) = self.expired_order.pop_front() {
                    self.expired_ids.remove(&old);
                }
            }
        }
    }

    fn prune_expired(&mut self, now: Instant) {
        let expired_keys: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, entry)| entry.expires_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired_keys {
            self.pending.remove(&key);
            self.record_expired(key);
        }
    }
}

/// RAII handle that ensures a pending approval entry is removed if the awaiting
/// task is cancelled or dropped (for example on client disconnect).
pub struct PendingApprovalHandle {
    pub approval_id: String,
    pub expires_at_ms: u64,
    inner: Arc<Mutex<GateInner>>,
}

impl Drop for PendingApprovalHandle {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.pending.remove(&self.approval_id);
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingApprovalSummary {
    pub approval_id: String,
    pub session_id: String,
    pub execution_id: String,
    pub tool_name: String,
    pub arguments_hash: String,
    pub permission_tier: PermissionTier,
}

#[derive(Default)]
pub struct ToolApprovalGate {
    inner: Arc<Mutex<GateInner>>,
}

impl ToolApprovalGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return `true` when `tool_name` / `safety` must pause for explicit user approval.
    pub fn requires_approval(tool_name: &str, safety: ToolSafety) -> bool {
        if matches!(tool_name, "run_command" | "write_file" | "edit_file") {
            return true;
        }
        if matches!(safety, ToolSafety::HighRisk | ToolSafety::Destructive) {
            return true;
        }
        infer_permission_tier(tool_name, safety, None).requires_approval()
    }

    pub fn hash_arguments(args: &serde_json::Value) -> String {
        let serialized = serde_json::to_string(args).unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(serialized.as_bytes());
        hex::encode(hasher.finalize())
    }

    pub fn request(
        &self,
        session_id: impl Into<String>,
        execution_id: impl Into<String>,
        tool_name: impl Into<String>,
        arguments_hash: impl Into<String>,
        permission_tier: PermissionTier,
        timeout: Duration,
    ) -> (PendingApprovalHandle, oneshot::Receiver<ApprovalDecision>) {
        let now = Instant::now();
        let expires_at = now + timeout;
        let now_epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let expires_at_ms = now_epoch_ms.saturating_add(timeout.as_millis() as u64);

        let approval_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.inner.lock().expect("approval gate lock poisoned");
            guard.prune_expired(now);
            guard.pending.insert(
                approval_id.clone(),
                PendingEntry {
                    session_id: session_id.into(),
                    execution_id: execution_id.into(),
                    tool_name: tool_name.into(),
                    arguments_hash: arguments_hash.into(),
                    permission_tier,
                    expires_at,
                    tx,
                },
            );
        }
        (
            PendingApprovalHandle {
                approval_id,
                expires_at_ms,
                inner: Arc::clone(&self.inner),
            },
            rx,
        )
    }

    /// Resolve a pending approval request, enforcing session binding, expiry, and
    /// single-use replay protection.
    pub fn resolve(
        &self,
        approval_id: &str,
        session_id: &str,
        approved: bool,
    ) -> Result<ApprovalDecision, ApprovalError> {
        let now = Instant::now();
        let mut guard = self.inner.lock().expect("approval gate lock poisoned");
        guard.prune_expired(now);

        if guard.resolved_ids.contains(approval_id) {
            return Err(ApprovalError::AlreadyResolved);
        }
        if guard.expired_ids.contains(approval_id) {
            return Err(ApprovalError::Expired);
        }
        let Some(existing) = guard.pending.get(approval_id) else {
            return Err(ApprovalError::NotFound);
        };
        if existing.session_id != session_id {
            return Err(ApprovalError::UnauthorizedSession);
        }
        let entry = guard
            .pending
            .remove(approval_id)
            .ok_or(ApprovalError::NotFound)?;
        let decision = if approved {
            ApprovalDecision::Approved
        } else {
            ApprovalDecision::Denied
        };
        guard.record_resolved(approval_id.to_string());
        let _ = entry.tx.send(decision);
        Ok(decision)
    }

    /// Wait for the user's decision up to `timeout`. Fails closed on timeout or cancellation.
    pub async fn wait_for_decision(
        handle: PendingApprovalHandle,
        rx: oneshot::Receiver<ApprovalDecision>,
        timeout: Duration,
    ) -> ApprovalOutcome {
        let inner = Arc::clone(&handle.inner);
        let id = handle.approval_id.clone();
        let res = tokio::time::timeout(timeout, rx).await;
        match res {
            Ok(Ok(ApprovalDecision::Approved)) => ApprovalOutcome::Approved,
            Ok(Ok(ApprovalDecision::Denied)) => ApprovalOutcome::Denied,
            Ok(Err(_)) => {
                drop(handle);
                ApprovalOutcome::Cancelled
            }
            Err(_) => {
                if let Ok(mut guard) = inner.lock()
                    && guard.pending.remove(&id).is_some()
                {
                    guard.record_expired(id);
                }
                drop(handle);
                ApprovalOutcome::TimedOut
            }
        }
    }

    pub fn pending_count(&self) -> usize {
        let mut guard = self.inner.lock().expect("approval gate lock poisoned");
        guard.prune_expired(Instant::now());
        guard.pending.len()
    }

    pub fn list_pending(&self, session_id: Option<&str>) -> Vec<PendingApprovalSummary> {
        let mut guard = self.inner.lock().expect("approval gate lock poisoned");
        guard.prune_expired(Instant::now());
        guard
            .pending
            .iter()
            .filter(|(_, e)| session_id.is_none_or(|s| e.session_id == s))
            .map(|(id, e)| PendingApprovalSummary {
                approval_id: id.clone(),
                session_id: e.session_id.clone(),
                execution_id: e.execution_id.clone(),
                tool_name: e.tool_name.clone(),
                arguments_hash: e.arguments_hash.clone(),
                permission_tier: e.permission_tier,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_vs_readonly_classification() {
        assert!(ToolApprovalGate::requires_approval(
            "run_command",
            ToolSafety::Destructive
        ));
        assert!(ToolApprovalGate::requires_approval(
            "write_file",
            ToolSafety::HighRisk
        ));
        assert!(ToolApprovalGate::requires_approval(
            "edit_file",
            ToolSafety::ModerateRisk
        ));
        assert!(!ToolApprovalGate::requires_approval(
            "read_file",
            ToolSafety::ReadOnly
        ));
        assert!(!ToolApprovalGate::requires_approval(
            "list_dir",
            ToolSafety::ReadOnly
        ));
        assert!(!ToolApprovalGate::requires_approval(
            "qr_generate",
            ToolSafety::LowRisk
        ));
    }

    #[tokio::test]
    async fn explicit_approval_allows_execution() {
        let gate = Arc::new(ToolApprovalGate::new());
        let (handle, rx) = gate.request(
            "sess-1",
            "exec-1",
            "write_file",
            "hash",
            PermissionTier::Restricted,
            Duration::from_secs(5),
        );
        let approval_id = handle.approval_id.clone();
        let gate2 = Arc::clone(&gate);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let res = gate2.resolve(&approval_id, "sess-1", true).unwrap();
            assert_eq!(res, ApprovalDecision::Approved);
        });
        let outcome = ToolApprovalGate::wait_for_decision(handle, rx, Duration::from_secs(5)).await;
        assert_eq!(outcome, ApprovalOutcome::Approved);
        assert_eq!(gate.pending_count(), 0);
    }

    #[tokio::test]
    async fn explicit_denial_blocks_execution() {
        let gate = Arc::new(ToolApprovalGate::new());
        let (handle, rx) = gate.request(
            "sess-2",
            "exec-2",
            "run_command",
            "hash",
            PermissionTier::Restricted,
            Duration::from_secs(5),
        );
        let approval_id = handle.approval_id.clone();
        gate.resolve(&approval_id, "sess-2", false).unwrap();
        let outcome = ToolApprovalGate::wait_for_decision(handle, rx, Duration::from_secs(5)).await;
        assert_eq!(outcome, ApprovalOutcome::Denied);
        assert_eq!(gate.pending_count(), 0);
    }

    #[tokio::test]
    async fn timeout_fails_closed_and_cleans_up_pending() {
        let gate = Arc::new(ToolApprovalGate::new());
        let (handle, rx) = gate.request(
            "sess-3",
            "exec-3",
            "run_command",
            "hash",
            PermissionTier::Restricted,
            Duration::from_millis(25),
        );
        let approval_id = handle.approval_id.clone();
        let outcome =
            ToolApprovalGate::wait_for_decision(handle, rx, Duration::from_millis(25)).await;
        assert_eq!(outcome, ApprovalOutcome::TimedOut);
        assert_eq!(gate.pending_count(), 0);
        // Late approval after timeout must be rejected as expired
        let err = gate.resolve(&approval_id, "sess-3", true).unwrap_err();
        assert_eq!(err, ApprovalError::Expired);
    }

    #[tokio::test]
    async fn duplicate_approvals_are_rejected() {
        let gate = Arc::new(ToolApprovalGate::new());
        let (handle, rx) = gate.request(
            "sess-4",
            "exec-4",
            "write_file",
            "hash",
            PermissionTier::Restricted,
            Duration::from_secs(5),
        );
        let approval_id = handle.approval_id.clone();
        assert_eq!(
            gate.resolve(&approval_id, "sess-4", true).unwrap(),
            ApprovalDecision::Approved
        );
        assert_eq!(
            gate.resolve(&approval_id, "sess-4", true).unwrap_err(),
            ApprovalError::AlreadyResolved
        );
        assert_eq!(
            gate.resolve(&approval_id, "sess-4", false).unwrap_err(),
            ApprovalError::AlreadyResolved
        );
        let outcome = ToolApprovalGate::wait_for_decision(handle, rx, Duration::from_secs(1)).await;
        assert_eq!(outcome, ApprovalOutcome::Approved);
    }

    #[tokio::test]
    async fn unauthorized_session_cannot_approve_another_sessions_operation() {
        let gate = Arc::new(ToolApprovalGate::new());
        let (handle, rx) = gate.request(
            "owner-session",
            "exec-5",
            "run_command",
            "hash",
            PermissionTier::Restricted,
            Duration::from_secs(5),
        );
        let approval_id = handle.approval_id.clone();
        let err = gate
            .resolve(&approval_id, "attacker-session", true)
            .unwrap_err();
        assert_eq!(err, ApprovalError::UnauthorizedSession);
        // Entry must remain pending for the legitimate session
        assert_eq!(gate.pending_count(), 1);
        gate.resolve(&approval_id, "owner-session", true).unwrap();
        let outcome = ToolApprovalGate::wait_for_decision(handle, rx, Duration::from_secs(1)).await;
        assert_eq!(outcome, ApprovalOutcome::Approved);
    }

    #[tokio::test]
    async fn client_cancellation_drops_handle_and_cleans_up_pending() {
        let gate = Arc::new(ToolApprovalGate::new());
        let (handle, rx) = gate.request(
            "sess-6",
            "exec-6",
            "edit_file",
            "hash",
            PermissionTier::Mutating,
            Duration::from_secs(30),
        );
        let approval_id = handle.approval_id.clone();
        assert_eq!(gate.pending_count(), 1);

        let waiter = tokio::spawn(async move {
            ToolApprovalGate::wait_for_decision(handle, rx, Duration::from_secs(30)).await
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        waiter.abort();
        let _ = waiter.await;

        assert_eq!(gate.pending_count(), 0);
        assert_eq!(
            gate.resolve(&approval_id, "sess-6", true).unwrap_err(),
            ApprovalError::NotFound
        );
    }
}
