//! One middleware per module, built on the traits in `tako_rs_core::middleware`.

/// Lets `wrap` and `middleware` take a [`Hook`](tako_rs_core::middleware::Hook) as it is.
macro_rules! install_hook {
  ($hook:ty) => {
    impl<M: tako_rs_core::router::Mode> tako_rs_core::middleware::Storable<M> for $hook {
      fn into_step(self) -> tako_rs_core::middleware::Step<M> {
        tako_rs_core::middleware::Step::hook(self)
      }
    }

    impl tako_rs_core::middleware::IntoMiddleware for $hook {
      fn into_middleware(
        self,
      ) -> impl Fn(
        tako_rs_core::types::Request,
        tako_rs_core::middleware::Next,
      ) -> std::pin::Pin<
        Box<dyn Future<Output = tako_rs_core::types::Response> + Send + 'static>,
      > + Clone
      + Send
      + Sync
      + 'static {
        tako_rs_core::middleware::from_hook(self)
      }
    }
  };
}

pub mod access_log;
pub mod alt_svc;
pub mod api_key_auth;
pub mod basic_auth;
pub mod bearer_auth;
pub mod body_limit;
pub mod circuit_breaker;
pub mod csrf;
pub mod etag;
pub mod healthcheck;
#[cfg(feature = "hmac-signature")]
#[cfg_attr(docsrs, doc(cfg(feature = "hmac-signature")))]
pub mod hmac_signature;
#[cfg(feature = "ip-filter")]
#[cfg_attr(docsrs, doc(cfg(feature = "ip-filter")))]
pub mod ip_filter;
#[cfg(feature = "json-schema")]
#[cfg_attr(docsrs, doc(cfg(feature = "json-schema")))]
pub mod json_schema;
pub mod jwt_auth;
pub mod problem_json;
pub mod request_id;
pub mod security_headers;
pub mod session;
pub mod tenant;
pub mod timeout;
pub mod traceparent;
pub mod upload_progress;
