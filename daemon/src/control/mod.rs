//! Control plane: swarm registration, health, roles, scheduling.

pub mod scheduler;
pub mod swarm;
pub mod swarm_broker;
pub mod vram_broker;

pub use scheduler::SchedulingEngine;
pub use swarm::{NodeInfo, SwarmControl};
pub use vram_broker::VramBroker;
