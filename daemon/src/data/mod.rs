//! Data plane: OpenAI-compatible gateway + smart router.

pub mod gateway;
pub mod limit;
pub mod routing;
pub mod streaming;

pub use gateway::{app, GatewayState};
pub use limit::RateLimiter;
pub use routing::Router as DataRouter;
