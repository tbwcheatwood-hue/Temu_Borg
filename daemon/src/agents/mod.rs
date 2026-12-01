use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentKind { Architect, Coder, Research, Executor, General }

pub struct AgentOrchestrator { max_depth: usize, calls: AtomicUsize }

impl AgentOrchestrator {
    pub fn new(max_depth: usize) -> Self { Self { max_depth, calls: AtomicUsize::new(0) } }
    pub fn can_delegate(&self, depth: usize) -> bool { depth < self.max_depth }
    pub fn delegate(&self, depth: usize) -> Result<usize, &'static str> {
        if !self.can_delegate(depth) { return Err("max delegation depth reached"); }
        Ok(self.calls.fetch_add(1, Ordering::SeqCst) + 1)
    }
    pub fn total_delegations(&self) -> usize { self.calls.load(Ordering::SeqCst) }
}
