use http::Method;
use http::StatusCode;
use tako::body::TakoBody;
use tako::router::Router;
use tako::testing::TestClient;
use tako::types::Request;

#[path = "middleware/auth.rs"]
mod auth;
#[path = "middleware/chain.rs"]
mod chain;
#[cfg(feature = "plugins")]
#[path = "middleware/compression.rs"]
mod compression;
#[path = "middleware/csrf.rs"]
mod csrf;
#[path = "middleware/health.rs"]
mod health;
#[path = "middleware/response.rs"]
mod response;
#[path = "middleware/session.rs"]
mod session;
