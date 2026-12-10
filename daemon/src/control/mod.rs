//! Control plane: swarm registration, health, roles, scheduling.

pub mod assimilate;
pub mod heartbeat_monitor;
pub mod role;
pub mod scheduler;
pub mod swarm;
pub mod swarm_broker;
pub mod diagnose;
pub mod triage;
pub mod vram_broker;

pub use scheduler::SchedulingEngine;
pub use role::{NodeMode, NodeRoleHandle, RolePeer};
pub use swarm::{
    ConnectionState, NodeInfo, PeerAvailability, SwarmControl, reconnect_base_ms, reconnect_delay,
};
pub use vram_broker::VramBroker;
