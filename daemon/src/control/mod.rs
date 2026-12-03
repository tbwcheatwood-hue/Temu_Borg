//! Control plane: swarm registration, health, roles, scheduling.

pub mod scheduler;
pub mod swarm;
pub mod swarm_broker;
pub mod vram_broker;
pub mod heartbeat_monitor;

pub use scheduler::SchedulingEngine;
pub use swarm::{ConnectionState, NodeInfo, PeerAvailability, SwarmControl};
pub use vram_broker::VramBroker;
