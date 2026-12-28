use std::future::Future;
use std::sync::Arc;

use anyhow::Result;
use tako_rs_core::middleware::Middleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::middleware::Storable;
use tako_rs_core::plugins::TakoPlugin;
use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::config::Config;
use super::middleware::handle_cors;

/// # Examples
///
/// ```rust
/// use tako::plugins::cors::{CorsPlugin, CorsBuilder};
/// use tako::plugins::TakoPlugin;
/// use tako::router::Router;
/// use http::Method;
///
/// // Basic setup with default permissive policy
/// let cors = CorsPlugin::default();
/// let mut router = Router::new();
/// router.plugin(cors);
///
/// // Custom restrictive policy for production
/// let prod_cors = CorsBuilder::new()
///     .allow_origin("https://myapp.com")
///     .allow_methods(&[Method::GET, Method::POST])
///     .allow_credentials(true)
///     .build();
/// router.plugin(prod_cors);
/// ```
#[derive(Clone, Default)]
#[doc(alias = "cors")]
pub struct CorsPlugin {
  pub(crate) cfg: Config,
}

impl<M: Mode> TakoPlugin<M> for CorsPlugin
where
  CorsLayer: Storable<M>,
{
  fn name(&self) -> &'static str {
    "CorsPlugin"
  }

  fn setup(&self, router: &Router<M>) -> Result<()> {
    router.wrap(CorsLayer {
      cfg: Arc::new(self.cfg.clone()),
    });
    Ok(())
  }
}

/// The middleware a [`CorsPlugin`] registers.
pub struct CorsLayer {
  cfg: Arc<Config>,
}

impl<M: Mode> Middleware<M> for CorsLayer {
  fn call(&self, req: Request, next: Next<M>) -> impl Future<Output = Response> + 'static {
    let cfg = self.cfg.clone();
    async move { handle_cors(req, next, &cfg).await }
  }
}
