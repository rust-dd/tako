use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use quinn_proto::StreamId;

use super::Quic;
use super::Tasks;
use super::wake::Ready;

/// What a driver runs on its QUIC connections: HTTP/3, or raw QUIC sessions.
pub(crate) trait App: Sized {
  type Conn: Conn<Self>;
  /// The result of a handler the application polls in place.
  type Done;

  /// The protocol's name in logs.
  const NAME: &'static str;

  /// How long connections may finish their work once shutdown starts.
  fn grace(&self) -> Duration;

  /// A connection the endpoint accepted.
  fn connect(&mut self, quic: Quic, io: &mut Io<'_, '_>) -> Self::Conn;

  /// Called once per driver poll, before any connection's work.
  fn begin(&mut self) {}

  /// Shutdown started; called before the connections hear of it.
  fn stop(&mut self) {}

  /// The next handler that finished, by connection.
  fn poll_done(&mut self, cx: &mut Context<'_>) -> Poll<Option<(usize, Self::Done)>>;
}

/// One connection of an [`App`].
pub(crate) trait Conn<A: App> {
  fn quic(&mut self) -> &mut Quic;

  /// Handles every event QUIC has for the connection.
  fn process(&mut self, app: &mut A, io: &mut Io<'_, '_>);

  /// A waker of stream `id`, or of the connection itself for `None`, fired.
  fn wake(&mut self, id: Option<StreamId>, app: &mut A, io: &mut Io<'_, '_>);

  fn done(&mut self, done: A::Done, app: &mut A, io: &mut Io<'_, '_>);

  /// The application's next deadline, besides QUIC's.
  fn deadline(&mut self) -> Option<Instant>;

  /// Work that outlives QUIC still runs, such as a session handler.
  fn is_running(&self) -> bool;

  /// Whether closing the connection now would cut off a handler, or a response that QUIC has
  /// not delivered yet.
  fn is_busy(&mut self) -> bool;

  /// Shutdown started.
  fn go_away(&mut self, now: Instant);

  /// While shutting down, closes the connection once its work is done, or at once when the
  /// grace period `expired`; `true` when it has something to send.
  fn drain(&mut self, expired: bool, now: Instant) -> bool;

  /// The driver drops the connection.
  fn finish(&mut self, io: &mut Io<'_, '_>);
}

/// Driver state a connection borrows while it handles its events.
pub(crate) struct Io<'a, 'b> {
  pub(crate) key: usize,
  pub(crate) now: Instant,
  pub(crate) cx: &'a mut Context<'b>,
  pub(crate) ready: &'a Arc<Ready>,
  pub(crate) tasks: &'a mut dyn Tasks,
}
