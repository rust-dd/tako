//! The two places Python code runs in: the event loop, and the threads for `def` handlers.

use std::os::unix::net::UnixStream;
use std::sync::Arc;

use crate::aio::Bridge;
use crate::pool::Pool;

pub struct Lanes {
  pub bridge: Bridge,
  pub pool: Pool,
}

impl Lanes {
  /// `wake` tells the event loop of queued jobs.
  pub fn start(wake: UnixStream, threads: usize) -> std::io::Result<Arc<Self>> {
    let lanes = Arc::new(Self {
      bridge: Bridge::new(wake),
      pool: Pool::new(threads),
    });
    if let Err(error) = lanes.pool.spawn(&lanes) {
      lanes.pool.stop();
      return Err(error);
    }
    Ok(lanes)
  }
}
