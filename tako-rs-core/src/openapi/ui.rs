//! Responders for Swagger UI, Scalar, `RapiDoc` and `Redoc` pages, which load the UI from a CDN.
//!
//! # Examples
//!
//! ```rust,ignore
//! use tako::openapi::ui::{SwaggerUi, Scalar, RapiDoc};
//! use tako::router::Router;
//!
//! let mut router = Router::new();
//!
//! // Serve Swagger UI at /docs
//! router.get("/docs", || async {
//!     SwaggerUi::new("/openapi.json")
//! });
//!
//! // Serve Scalar at /scalar
//! router.get("/scalar", || async {
//!     Scalar::new("/openapi.json")
//! });
//!
//! // Serve RapiDoc at /rapidoc
//! router.get("/rapidoc", || async {
//!     RapiDoc::new("/openapi.json")
//! });
//! ```

mod escape;
mod rapidoc;
mod redoc;
mod scalar;
mod swagger;

pub use rapidoc::RapiDoc;
pub use rapidoc::RapiDocRenderStyle;
pub use rapidoc::RapiDocTheme;
pub use redoc::Redoc;
pub use scalar::Scalar;
pub use scalar::ScalarTheme;
pub use swagger::SwaggerUi;
