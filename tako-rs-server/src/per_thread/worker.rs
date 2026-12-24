use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use tako_rs_core::router::Router;
use tako_rs_core::server_support::UpgradeSupervisor;
use tokio::runtime::Builder;
use tokio::task::LocalSet;

use crate::per_thread::PerThreadError;
use crate::per_thread::PerThreadErrorKind;
use crate::per_thread::balance::Balanced;
use crate::per_thread::balance::WorkerBalance;
use crate::per_thread::config::PerThreadConfig;
use crate::per_thread::listener::bind_reuseport;
use crate::per_thread::shutdown::PerThreadShutdown;
use crate::serve::Protocol;
use crate::serve::on_tokio::Spawn;
use crate::serve::on_tokio::accept_loop;

pub(crate) fn worker_main(
  worker_id: usize,
  addr: SocketAddr,
  router: Arc<Router>,
  cfg: PerThreadConfig,
  shutdown: PerThreadShutdown,
  balance: Option<WorkerBalance>,
  protocol: Protocol,
) -> Result<(), PerThreadError> {
  if cfg.pin_to_core {
    crate::per_thread::affinity::pin_to_core(worker_id);
  }

  let rt = Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|e| PerThreadError::new(worker_id, PerThreadErrorKind::Startup, e))?;

  let supervisor = shutdown.clone();
  // The accept loop runs as its own task, so the `LocalSet` re-polls only its
  // join handle, not the whole accept `select!`, each time a connection wakes.
  let serve = async move {
    #[cfg(feature = "plugins")]
    if let Err(error) = router.setup_plugins_once() {
      return Err(PerThreadError::new(
        worker_id,
        PerThreadErrorKind::Startup,
        io::Error::other(error.clone()),
      ));
    }

    let config = cfg.server_config();
    let upgrades = UpgradeSupervisor::default();
    let stop = shutdown.notified();
    let bound = bind_reuseport(addr, cfg.backlog);
    let served = match (bound, balance) {
      (Ok(listener), None) => {
        shutdown.report_bind_success(worker_id);
        accept_loop(
          listener,
          router,
          protocol,
          &config,
          stop,
          upgrades,
          Spawn::Local,
        )
        .await
      }
      (bound, Some(balance)) => {
        let listener = match bound {
          Ok(listener) => {
            shutdown.report_bind_success(worker_id);
            Some(listener)
          }
          Err(e) => {
            tracing::warn!("worker {worker_id}: bind failed, serving handed-over connections: {e}");
            shutdown.report_handoff_only(worker_id, e);
            None
          }
        };
        let label = listener
          .as_ref()
          .and_then(|listener| listener.local_addr().ok())
          .unwrap_or(addr)
          .to_string();
        let listener = Balanced {
          listener,
          balance,
          worker: worker_id,
          label,
        };
        accept_loop(
          listener,
          router,
          protocol,
          &config,
          stop,
          upgrades,
          Spawn::Local,
        )
        .await
      }
      (Err(e), None) => {
        tracing::error!("worker {worker_id}: bind failed: {e}");
        return Err(PerThreadError::new(worker_id, PerThreadErrorKind::Bind, e));
      }
    };
    served.map_err(|error| {
      PerThreadError::new(worker_id, PerThreadErrorKind::Io, io::Error::other(error))
    })
  };

  let local = LocalSet::new();
  supervisor.supervise_runtime(worker_id, || {
    local.block_on(&rt, async move {
      match tokio::task::spawn_local(serve).await {
        Ok(result) => result,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => Err(PerThreadError::new(
          worker_id,
          PerThreadErrorKind::Io,
          io::Error::other(error),
        )),
      }
    })
  })
}
