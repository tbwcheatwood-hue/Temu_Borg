//! Data plane: OpenAI-compatible gateway + smart router.

pub mod gateway;
pub mod routing;
pub mod streaming;

pub use gateway::{app, GatewayState};
pub use routing::Router as DataRouter;
