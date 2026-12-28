use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use async_graphql::http::ClientMessage;
use async_graphql::http::WebSocketProtocols;
use async_graphql::http::WsMessage;
use futures_util::Stream;
use futures_util::StreamExt as _;
use parking_lot::Mutex;

const REFUSAL: &str = "Too many operations run on this connection.";

/// How many operations one connection runs at a time, and the size of their messages together.
#[derive(Clone, Copy)]
pub(in crate::graphql) struct OperationLimits {
  pub(in crate::graphql) operations: usize,
  pub(in crate::graphql) bytes: usize,
}

impl Default for OperationLimits {
  fn default() -> Self {
    Self {
      operations: 100,
      bytes: 1024 * 1024,
    }
  }
}

/// The operations running on one connection, and the one just refused.
pub(super) struct Operations {
  limits: OperationLimits,
  running: AtomicUsize,
  bytes: AtomicUsize,
  refused: Mutex<Option<String>>,
}

/// Lives in the request's data, which async-graphql keeps as long as the operation runs.
struct Running {
  operations: Arc<Operations>,
  bytes: usize,
}

impl Drop for Running {
  fn drop(&mut self) {
    self.operations.running.fetch_sub(1, Ordering::Relaxed);
    self
      .operations
      .bytes
      .fetch_sub(self.bytes, Ordering::Relaxed);
  }
}

impl Operations {
  pub(super) fn new(limits: OperationLimits) -> Arc<Self> {
    Arc::new(Self {
      limits,
      running: AtomicUsize::new(0),
      bytes: AtomicUsize::new(0),
      refused: Mutex::new(None),
    })
  }

  // Only the connection's task starts operations, so the check cannot be overtaken.
  fn start(self: &Arc<Self>, bytes: usize) -> Option<Running> {
    let left = self
      .limits
      .bytes
      .saturating_sub(self.bytes.load(Ordering::Relaxed));
    if self.running.load(Ordering::Relaxed) >= self.limits.operations || bytes > left {
      return None;
    }
    self.running.fetch_add(1, Ordering::Relaxed);
    self.bytes.fetch_add(bytes, Ordering::Relaxed);
    Some(Running {
      operations: Arc::clone(self),
      bytes,
    })
  }
}

/// The client's messages without the operations over the limits.
pub(super) struct Admitted<S> {
  pub(super) stream: S,
  pub(super) operations: Arc<Operations>,
}

impl<S> Stream for Admitted<S>
where
  S: Stream + Unpin,
  S::Item: AsRef<[u8]>,
{
  type Item = serde_json::Result<ClientMessage>;

  fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    // `Answers` sends the refusal and polls again.
    if self.operations.refused.lock().is_some() {
      return Poll::Pending;
    }
    let Some(data) = ready!(self.stream.poll_next_unpin(cx)) else {
      return Poll::Ready(None);
    };
    let mut message = ClientMessage::from_bytes(data.as_ref());
    if let Ok(ClientMessage::Start { id, payload }) = &mut message {
      let Some(running) = self.operations.start(data.as_ref().len()) else {
        *self.operations.refused.lock() = Some(std::mem::take(id));
        return Poll::Pending;
      };
      payload.data.insert(running);
    }
    Poll::Ready(Some(message))
  }
}

/// The server's messages, with an error for each operation refused.
pub(super) struct Answers<S> {
  pub(super) stream: S,
  pub(super) operations: Arc<Operations>,
  pub(super) protocol: WebSocketProtocols,
}

impl<S> Answers<S> {
  fn refusal(&self) -> Option<WsMessage> {
    let id = self.operations.refused.lock().take()?;
    let error = serde_json::json!({ "message": REFUSAL });
    let payload = match self.protocol {
      WebSocketProtocols::SubscriptionsTransportWS => error,
      WebSocketProtocols::GraphQLWS => serde_json::json!([error]),
    };
    let message = serde_json::json!({ "type": "error", "id": id, "payload": payload });
    Some(WsMessage::Text(message.to_string()))
  }
}

impl<S> Stream for Answers<S>
where
  S: Stream<Item = WsMessage> + Unpin,
{
  type Item = WsMessage;

  fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    if let Some(refusal) = self.refusal() {
      return Poll::Ready(Some(refusal));
    }
    match self.stream.poll_next_unpin(cx) {
      Poll::Pending => self
        .refusal()
        .map_or(Poll::Pending, |refusal| Poll::Ready(Some(refusal))),
      ready @ Poll::Ready(_) => ready,
    }
  }
}
