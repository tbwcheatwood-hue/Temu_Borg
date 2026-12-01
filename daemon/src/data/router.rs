//! Data plane: smart router.
//!
//! Delegates candidate scoring to the control-plane scheduling engine.

use crate::control::scheduler::SchedulingEngine;
use std::sync::Arc;

/// Smart router: scores candidate nodes and selects the best target for a request.
pub struct SmartRouter {
    scheduler: Arc<SchedulingEngine>,
}

impl SmartRouter {
    pub fn new() -> Self {
        Self {
            scheduler: Arc::new(SchedulingEngine::new()),
        }
    }

    pub fn scheduler(&self) -> &Arc<SchedulingEngine> {
        &self.scheduler
    }
}

impl Default for SmartRouter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn router_constructs() {
        let _r = SmartRouter::new();
    }
}
