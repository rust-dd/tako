//! Tests that hold on either runtime. The crate that includes them brings the server's builder.

mod compression_trailers;
mod config_startup;
mod h2_keep_alive;
mod h2_response_headers;
mod h2_settings;
#[cfg(feature = "http3")]
#[path = "../support/h3.rs"]
mod h3;
mod h3_body_error;
mod h3_lifecycle;
mod h3_metadata;
mod h3_request_cancel;
mod h3_response_headers;
mod header_deadline;
mod lifecycle;
mod proxy_protocol_http;
mod raw_limits;
#[cfg(any(feature = "http2", feature = "http3"))]
mod response_headers;
mod sse_http1;
mod supervision;
mod tenant_authority;
#[cfg(feature = "tls")]
#[path = "../support/tls.rs"]
mod tls;
pub mod unix_http;
mod upgrade_lease;
mod webtransport;
mod webtransport_requests;

/// Serves `router` over HTTP/3 and gives `test` a connected client.
#[cfg(feature = "http3")]
fn run_h3<F, Fut>(router: tako_rs_core::router::Router, test: F)
where
  F: FnOnce(h3::Client) -> Fut,
  Fut: Future<Output = ()>,
{
  use std::time::Duration;

  let (certificate, tls) = tls::identity();
  tokio::runtime::Runtime::new().unwrap().block_on(async {
    let server = crate::builder()
      .listen(tako_rs_server::H3(tls), "127.0.0.1:0")
      .start(router)
      .unwrap();
    let client = h3::Client::new(server.local_addr().unwrap(), certificate).await;
    tokio::time::timeout(Duration::from_secs(5), test(client))
      .await
      .unwrap();
    server.shutdown(Duration::from_secs(10)).await.unwrap();
  });
}
