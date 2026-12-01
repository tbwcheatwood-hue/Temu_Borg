//! Data plane: OpenAI-compatible gateway + smart router.

pub mod gateway;
pub mod router;
pub mod streaming;
pub mod routing;

pub use gateway::{app, GatewayState, OpenAIGateway};
pub use router::SmartRouter;
pub use routing::Router as DataRouter;
