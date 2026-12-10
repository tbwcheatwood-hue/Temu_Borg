//! Daemon-managed registry for long-running MCP tool executions.
//!
//! A synchronous MCP call is bounded by the 30 s tool timeout. Work that needs
//! longer (a large build, a model conversion) runs as an async task instead:
//! the caller gets a `task_id` at once, polls `GET /api/mcp/tasks/:id`, streams
//! incremental output over SSE, and can cancel the task. Cancellation is sticky
//! so a late exit code cannot move a cancelled task back to `completed`.
//!
//! The registry owns no processes. The caller that runs the tool owns the child
//! and tears it down with the shared process-group helpers in `crate::process`.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

/// Bytes kept per output stream. Older bytes are dropped with a marker so a
/// chatty tool cannot grow the registry without limit.
const OUTPUT_CAP_BYTES: usize = 64 * 1024;
const BROADCAST_CAPACITY: usize = 256;

/// Lifecycle of one async MCP task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    #[default]
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl TaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// A terminal task never changes state again.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

impl std::fmt::Display for TaskState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Public view of one task, as returned by the task API and the SSE stream.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub task_id: String,
    pub tool: String,
    pub node_id: String,
    pub state: TaskState,
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl TaskSnapshot {
    pub fn is_terminal(&self) -> bool {
        self.state.is_terminal()
    }
}

struct TaskRecord {
    snapshot: TaskSnapshot,
    deadline: Instant,
    cancel_requested: bool,
}

#[derive(Default)]
struct Inner {
    tasks: HashMap<String, TaskRecord>,
    /// Creation order, oldest first. Drives eviction and list order.
    order: Vec<String>,
}

/// Shared registry of async MCP tasks.
pub struct TaskRegistry {
    max_tasks: usize,
    timeout: Duration,
    inner: Mutex<Inner>,
    tx: broadcast::Sender<TaskSnapshot>,
}

impl TaskRegistry {
    pub fn new(max_tasks: usize, timeout: Duration) -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            max_tasks: max_tasks.max(1),
            timeout,
            inner: Mutex::new(Inner::default()),
            tx,
        }
    }

    /// Hard ceiling for one task, exposed for the caller's watchdog.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn max_tasks(&self) -> usize {
        self.max_tasks
    }

    /// Subscribe to every task update. A slow subscriber may lag; it then sees
    /// a `Lagged` error and can re-read `list()`.
    pub fn subscribe(&self) -> broadcast::Receiver<TaskSnapshot> {
        self.tx.subscribe()
    }

    /// Register a queued task and return its id.
    pub fn create(&self, tool: &str, node_id: &str) -> String {
        let task_id = uuid::Uuid::new_v4().to_string();
        let snapshot = TaskSnapshot {
            task_id: task_id.clone(),
            tool: tool.to_string(),
            node_id: node_id.to_string(),
            state: TaskState::Queued,
            created_at_ms: now_ms(),
            ..Default::default()
        };
        let record = TaskRecord {
            snapshot: snapshot.clone(),
            deadline: Instant::now() + self.timeout,
            cancel_requested: false,
        };
        {
            let mut inner = self.inner.lock().unwrap();
            inner.tasks.insert(task_id.clone(), record);
            inner.order.push(task_id.clone());
        }
        self.publish(snapshot);
        task_id
    }

    /// Move a queued task to `running`. A terminal task stays terminal.
    pub fn mark_running(&self, task_id: &str) {
        self.update(task_id, |snapshot| {
            if snapshot.state == TaskState::Queued {
                snapshot.state = TaskState::Running;
                snapshot.started_at_ms = Some(now_ms());
            }
        });
    }

    pub fn append_stdout(&self, task_id: &str, chunk: &str) {
        self.update(task_id, |snapshot| push_bounded(&mut snapshot.stdout, chunk));
    }

    pub fn append_stderr(&self, task_id: &str, chunk: &str) {
        self.update(task_id, |snapshot| push_bounded(&mut snapshot.stderr, chunk));
    }

    /// Set progress in `0.0..=1.0`. A value outside the range is clamped.
    pub fn set_progress(&self, task_id: &str, progress: f64) {
        self.update(task_id, |snapshot| {
            snapshot.progress = Some(progress.clamp(0.0, 1.0));
        });
    }

    /// Finish a task with a process exit code. Exit code 0 is `completed`, any
    /// other code is `failed`. A cancelled task stays `cancelled`.
    pub fn finish(&self, task_id: &str, exit_code: i32) {
        let cancelled = self.cancel_requested(task_id);
        self.update(task_id, |snapshot| {
            if snapshot.state.is_terminal() {
                return;
            }
            snapshot.exit_code = Some(exit_code);
            snapshot.finished_at_ms = Some(now_ms());
            snapshot.progress = Some(1.0);
            snapshot.state = if cancelled {
                TaskState::Cancelled
            } else if exit_code == 0 {
                TaskState::Completed
            } else {
                TaskState::Failed
            };
        });
    }

    /// Mark a task failed with an error message.
    pub fn fail(&self, task_id: &str, error: &str) {
        let cancelled = self.cancel_requested(task_id);
        self.update(task_id, |snapshot| {
            if snapshot.state.is_terminal() {
                return;
            }
            snapshot.finished_at_ms = Some(now_ms());
            snapshot.error = Some(error.to_string());
            snapshot.state = if cancelled {
                TaskState::Cancelled
            } else {
                TaskState::Failed
            };
        });
    }

    /// True when a cancel was requested, so the runner can stop the child.
    pub fn cancel_requested(&self, task_id: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .tasks
            .get(task_id)
            .is_some_and(|record| record.cancel_requested)
    }

    /// Request cancellation. A finished task is a no-op and comes back as-is.
    pub fn cancel(&self, task_id: &str) -> Option<TaskSnapshot> {
        let mut published = None;
        {
            let mut inner = self.inner.lock().unwrap();
            if let Some(record) = inner.tasks.get_mut(task_id)
                && !record.snapshot.state.is_terminal()
            {
                record.cancel_requested = true;
                record.snapshot.state = TaskState::Cancelled;
                record.snapshot.finished_at_ms = Some(now_ms());
                published = Some(record.snapshot.clone());
            }
        }
        if let Some(snapshot) = published {
            self.publish(snapshot);
        }
        self.get(task_id)
    }

    pub fn get(&self, task_id: &str) -> Option<TaskSnapshot> {
        self.inner
            .lock()
            .unwrap()
            .tasks
            .get(task_id)
            .map(|record| record.snapshot.clone())
    }

    /// Newest first. Trims finished tasks over the cap before listing.
    pub fn list(&self) -> Vec<TaskSnapshot> {
        let mut inner = self.inner.lock().unwrap();
        self.evict_locked(&mut inner);
        inner
            .order
            .iter()
            .rev()
            .filter_map(|id| inner.tasks.get(id))
            .map(|record| record.snapshot.clone())
            .collect()
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().tasks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fail every non-terminal task past its deadline. Returns what changed so
    /// the caller can tear down the matching child processes.
    pub fn sweep_timeouts(&self) -> Vec<TaskSnapshot> {
        let now = Instant::now();
        let mut timed_out = Vec::new();
        {
            let mut inner = self.inner.lock().unwrap();
            for record in inner.tasks.values_mut() {
                if record.snapshot.state.is_terminal() || record.deadline > now {
                    continue;
                }
                if record.cancel_requested {
                    record.snapshot.state = TaskState::Cancelled;
                } else {
                    record.snapshot.state = TaskState::Failed;
                    record.snapshot.error = Some(format!(
                        "async task exceeded its {}s timeout",
                        self.timeout.as_secs()
                    ));
                }
                record.snapshot.finished_at_ms = Some(now_ms());
                timed_out.push(record.snapshot.clone());
            }
        }
        for snapshot in &timed_out {
            self.publish(snapshot.clone());
        }
        timed_out
    }

    /// Drop the oldest finished tasks until the registry is back under
    /// `max_tasks`. Running tasks are never evicted.
    pub fn take_finished_for_eviction(&self) -> Vec<String> {
        let mut inner = self.inner.lock().unwrap();
        self.evict_locked(&mut inner)
    }

    fn evict_locked(&self, inner: &mut Inner) -> Vec<String> {
        let mut removed = Vec::new();
        while inner.tasks.len() > self.max_tasks {
            let Some(index) = inner.order.iter().position(|id| {
                inner
                    .tasks
                    .get(id)
                    .is_some_and(|record| record.snapshot.state.is_terminal())
            }) else {
                break;
            };
            let id = inner.order.remove(index);
            inner.tasks.remove(&id);
            removed.push(id);
        }
        removed
    }

    /// Apply one snapshot mutation and publish the result. Terminal tasks are
    /// skipped by the mutation itself, never by the caller.
    fn update(&self, task_id: &str, mutate: impl FnOnce(&mut TaskSnapshot)) {
        let mut published = None;
        {
            let mut inner = self.inner.lock().unwrap();
            if let Some(record) = inner.tasks.get_mut(task_id) {
                let before = record.snapshot.clone();
                mutate(&mut record.snapshot);
                if record.snapshot != before {
                    published = Some(record.snapshot.clone());
                }
            }
        }
        if let Some(snapshot) = published {
            self.publish(snapshot);
        }
    }

    fn publish(&self, snapshot: TaskSnapshot) {
        let _ = self.tx.send(snapshot);
    }
}

/// Append text, keeping only the newest [`OUTPUT_CAP_BYTES`] on a boundary.
fn push_bounded(target: &mut String, chunk: &str) {
    target.push_str(chunk);
    if target.len() <= OUTPUT_CAP_BYTES {
        return;
    }
    let mut cut = target.len() - OUTPUT_CAP_BYTES;
    while cut < target.len() && !target.is_char_boundary(cut) {
        cut += 1;
    }
    let tail = target[cut..].to_string();
    target.clear();
    target.push_str("... [earlier output truncated] ...\n");
    target.push_str(&tail);
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> TaskRegistry {
        TaskRegistry::new(8, Duration::from_secs(60))
    }

    #[test]
    fn a_task_moves_queued_running_completed() {
        let registry = registry();
        let id = registry.create("run_command", "aa");
        let queued = registry.get(&id).expect("task exists");
        assert_eq!(queued.state, TaskState::Queued);
        assert!(queued.started_at_ms.is_none());

        registry.mark_running(&id);
        registry.append_stdout(&id, "building\n");
        registry.set_progress(&id, 0.5);
        let running = registry.get(&id).expect("task exists");
        assert_eq!(running.state, TaskState::Running);
        assert!(running.started_at_ms.is_some());
        assert_eq!(running.stdout, "building\n");
        assert_eq!(running.progress, Some(0.5));

        registry.finish(&id, 0);
        let done = registry.get(&id).expect("task exists");
        assert_eq!(done.state, TaskState::Completed);
        assert_eq!(done.exit_code, Some(0));
        assert!(done.finished_at_ms.is_some());
        assert_eq!(done.progress, Some(1.0));
    }

    #[test]
    fn a_non_zero_exit_code_fails_the_task() {
        let registry = registry();
        let id = registry.create("run_command", "aa");
        registry.mark_running(&id);
        registry.append_stderr(&id, "boom\n");
        registry.finish(&id, 2);
        let done = registry.get(&id).expect("task exists");
        assert_eq!(done.state, TaskState::Failed);
        assert_eq!(done.exit_code, Some(2));
        assert_eq!(done.stderr, "boom\n");
    }

    #[test]
    fn cancel_is_sticky_and_a_running_task_can_be_cancelled() {
        let registry = registry();
        let id = registry.create("run_command", "aa");
        registry.mark_running(&id);
        let cancelled = registry.cancel(&id).expect("task exists");
        assert_eq!(cancelled.state, TaskState::Cancelled);
        assert!(registry.cancel_requested(&id));

        // A late finish must not resurrect the task.
        registry.finish(&id, 0);
        let after = registry.get(&id).expect("task exists");
        assert_eq!(after.state, TaskState::Cancelled);
        assert_eq!(after.finished_at_ms, cancelled.finished_at_ms);
    }

    #[test]
    fn cancelling_a_finished_task_is_a_no_op() {
        let registry = registry();
        let id = registry.create("run_command", "aa");
        registry.finish(&id, 0);
        let snapshot = registry.cancel(&id).expect("task exists");
        assert_eq!(snapshot.state, TaskState::Completed);
        assert_eq!(snapshot.exit_code, Some(0));
        assert!(!registry.cancel_requested(&id));
    }

    #[test]
    fn a_missing_task_has_no_snapshot_and_cancel_returns_none() {
        let registry = registry();
        assert!(registry.get("nope").is_none());
        assert!(registry.cancel("nope").is_none());
        assert!(!registry.cancel_requested("nope"));
    }

    #[test]
    fn eviction_keeps_the_newest_finished_tasks() {
        let registry = TaskRegistry::new(2, Duration::from_secs(60));
        let first = registry.create("a", "n");
        registry.finish(&first, 0);
        let second = registry.create("b", "n");
        registry.finish(&second, 0);
        let third = registry.create("c", "n");
        registry.finish(&third, 0);

        let listed = registry.list();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|task| task.task_id != first));
        assert_eq!(listed[0].task_id, third);
        assert_eq!(listed[1].task_id, second);
        assert_eq!(registry.len(), 2);
    }

    #[test]
    fn eviction_never_drops_a_running_task() {
        let registry = TaskRegistry::new(2, Duration::from_secs(60));
        let running = registry.create("a", "n");
        registry.mark_running(&running);
        let done = registry.create("b", "n");
        registry.finish(&done, 0);
        let queued = registry.create("c", "n");
        let removed = registry.take_finished_for_eviction();
        assert_eq!(removed, vec![done.clone()]);
        assert!(registry.get(&running).is_some());
        assert!(registry.get(&queued).is_some());
        assert!(registry.get(&done).is_none());
    }

    #[tokio::test]
    async fn a_subscriber_receives_every_update() {
        let registry = registry();
        let mut rx = registry.subscribe();
        let id = registry.create("run_command", "aa");
        let created = rx.recv().await.expect("create event");
        assert_eq!(created.task_id, id);
        assert_eq!(created.state, TaskState::Queued);

        registry.mark_running(&id);
        let started = rx.recv().await.expect("running event");
        assert_eq!(started.state, TaskState::Running);

        registry.append_stdout(&id, "line\n");
        let output = rx.recv().await.expect("stdout event");
        assert_eq!(output.stdout, "line\n");
    }

    #[test]
    fn output_stays_bounded() {
        let registry = registry();
        let id = registry.create("run_command", "aa");
        let chunk = "x".repeat(8 * 1024);
        for _ in 0..12 {
            registry.append_stdout(&id, &chunk);
        }
        let snapshot = registry.get(&id).expect("task exists");
        assert!(snapshot.stdout.len() <= OUTPUT_CAP_BYTES + 64);
        assert!(snapshot.stdout.starts_with("... [earlier output truncated]"));
    }

    #[test]
    fn a_task_past_its_deadline_is_failed_by_the_sweep() {
        let registry = TaskRegistry::new(4, Duration::from_millis(10));
        let id = registry.create("run_command", "aa");
        registry.mark_running(&id);
        std::thread::sleep(Duration::from_millis(25));
        let swept = registry.sweep_timeouts();
        assert_eq!(swept.len(), 1);
        let snapshot = registry.get(&id).expect("task exists");
        assert_eq!(snapshot.state, TaskState::Failed);
        assert!(
            snapshot.error.unwrap_or_default().contains("timeout"),
            "error should name the timeout"
        );
    }

    #[test]
    fn progress_is_clamped() {
        let registry = registry();
        let id = registry.create("run_command", "aa");
        registry.set_progress(&id, 7.5);
        assert_eq!(registry.get(&id).unwrap().progress, Some(1.0));
        registry.set_progress(&id, -1.0);
        assert_eq!(registry.get(&id).unwrap().progress, Some(0.0));
    }
}
