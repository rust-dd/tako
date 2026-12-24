use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use tako_rs_core::router::Router;
use tako_rs_core::server_support::UpgradeSupervisor;

use crate::per_thread::PerThreadError;
use crate::per_thread::PerThreadErrorKind;
use crate::per_thread::config::PerThreadConfig;
use crate::per_thread::listener::bind_reuseport_compio;
use crate::per_thread::shutdown::PerThreadShutdown;
use crate::serve::Protocol;
use crate::serve::on_compio::accept_loop;

pub(crate) fn worker_main_compio(
  worker_id: usize,
  addr: SocketAddr,
  router: Arc<Router>,
  cfg: PerThreadConfig,
  shutdown: PerThreadShutdown,
  protocol: Protocol,
) -> Result<(), PerThreadError> {
  if cfg.pin_to_core {
    crate::per_thread::affinity::pin_to_core(worker_id);
  }

  let rt = compio::runtime::RuntimeBuilder::new()
    .build()
    .map_err(|e| PerThreadError::new(worker_id, PerThreadErrorKind::Startup, e))?;

  let supervisor = shutdown.clone();
  let serve = async move {
    #[cfg(feature = "plugins")]
    if let Err(error) = router.setup_plugins_once() {
      return Err(PerThreadError::new(
        worker_id,
        PerThreadErrorKind::Startup,
        io::Error::other(error.clone()),
      ));
    }

    let listener = match bind_reuseport_compio(addr, cfg.backlog) {
      Ok(listener) => {
        shutdown.report_bind_success(worker_id);
        listener
      }
      Err(e) => {
        tracing::error!("worker {worker_id}: bind failed: {e}");
        return Err(PerThreadError::new(worker_id, PerThreadErrorKind::Bind, e));
      }
    };
    let config = cfg.server_config();
    let upgrades = UpgradeSupervisor::default();
    accept_loop(
      listener,
      router,
      protocol,
      &config,
      shutdown.notified(),
      upgrades,
    )
    .await
    .map_err(|error| {
      PerThreadError::new(worker_id, PerThreadErrorKind::Io, io::Error::other(error))
    })
  };

  supervisor.supervise_runtime(worker_id, || rt.block_on(serve))
}
