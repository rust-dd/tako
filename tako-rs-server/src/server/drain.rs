use tokio_util::sync::CancellationToken;

/// Tells streams and background tasks that a server drains, so that they can end by themselves.
/// Give it to [`ServerBuilder::drain_signal`](super::ServerBuilder::drain_signal); clones share
/// one state.
#[derive(Clone, Debug, Default)]
pub struct DrainSignal(CancellationToken);

impl DrainSignal {
  #[must_use]
  pub fn new() -> Self {
    Self::default()
  }

  /// Resolves once the server stops accepting, or at once if it already has.
  pub fn begun(&self) -> impl Future<Output = ()> + Send + use<> {
    self.0.clone().cancelled_owned()
  }

  pub fn has_begun(&self) -> bool {
    self.0.is_cancelled()
  }

  pub(super) fn begin(&self) {
    self.0.cancel();
  }
}
