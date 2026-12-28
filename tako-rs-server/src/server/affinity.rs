//! Pins a worker thread to its core.

/// Pins the calling thread to core `worker_id`, warning and running unpinned when it cannot.
#[cfg(feature = "affinity")]
pub(crate) fn pin_to_core(worker_id: usize) {
  let Some(ids) = core_affinity::get_core_ids() else {
    tracing::warn!(
      worker_id,
      "pin_to_core: core ids unavailable; running without affinity"
    );
    return;
  };
  let Some(id) = ids.get(worker_id) else {
    tracing::warn!(
      worker_id,
      available_cores = ids.len(),
      "pin_to_core: more workers than cores; running without affinity"
    );
    return;
  };
  if !core_affinity::set_for_current(*id) {
    tracing::warn!(
      worker_id,
      "pin_to_core: setting affinity failed; running without it"
    );
  }
}

#[cfg(not(feature = "affinity"))]
pub(crate) fn pin_to_core(worker_id: usize) {
  if worker_id == 0 {
    tracing::warn!("pin_to_core needs the `affinity` feature; running without affinity");
  }
}
