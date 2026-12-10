//! Data plane: OpenAI-compatible gateway + smart router.

pub mod agent;
pub mod gateway;
pub mod limit;
pub mod orchestrate;
pub mod prefix_cache;
pub mod preflight;
pub mod routing;
pub mod streaming;

pub use gateway::{GatewayState, app};
pub use limit::RateLimiter;
pub use routing::Router as DataRouter;
