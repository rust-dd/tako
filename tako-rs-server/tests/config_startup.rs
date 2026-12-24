#![cfg(feature = "plugins")]

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use tako_rs_core::plugins::TakoPlugin;
use tako_rs_core::router::Router;
use tako_rs_server::Http1;
use tako_rs_server::ServerConfig;
use tako_rs_server::ServerConfigError;

#[path = "support/server.rs"]
mod server;

#[derive(Clone)]
struct StartupPlugin(Arc<AtomicBool>);

impl TakoPlugin for StartupPlugin {
  fn name(&self) -> &'static str {
    "startup-state"
  }

  fn setup(&self, router: &Router) -> anyhow::Result<()> {
    self.0.store(true, Ordering::SeqCst);
    router.middleware(|request, next| async move { next.run(request).await });
    Ok(())
  }
}

#[tokio::test]
async fn invalid_configuration_does_not_initialize_plugins() {
  let initialized = Arc::new(AtomicBool::new(false));
  let mut router = Router::new();
  router.plugin(StartupPlugin(initialized.clone()));
  let error = server::builder()
    .config(ServerConfig {
      max_connections: Some(0),
      ..ServerConfig::default()
    })
    .listen(Http1, "127.0.0.1:0")
    .start(router)
    .unwrap_err();

  assert_eq!(
    error.downcast_ref::<ServerConfigError>().unwrap().field(),
    "max_connections"
  );
  assert!(!initialized.load(Ordering::SeqCst));
}
