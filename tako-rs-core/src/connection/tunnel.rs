//! A WebSocket on one stream of an HTTP/2 or HTTP/3 connection (RFC 8441, RFC 9220).

use std::io;
use std::io::IoSlice;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use std::task::ready;

use bytes::Buf;
use bytes::Bytes;
use bytes::BytesMut;
use http::HeaderValue;
use http::Method;
use http::StatusCode;
use http::header;
use http_body::Body;
use tako_rs_io::conn::UpgradeRegistry;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;
use tokio::sync::oneshot;

use crate::body::BodySender;
use crate::body::TakoBody;
use crate::router::empty_status_response;
use crate::types::Request;
use crate::types::Response;
use crate::upgrade::Upgraded;

/// Bytes written to a stream that its connection has not taken yet, past which writes wait.
const WRITE_BUFFER: usize = 64 << 10;

/// The stream of a WebSocket's CONNECT while the router answers it.
pub(super) struct Tunnel {
  incoming: TakoBody,
  upgrade: oneshot::Sender<Upgraded>,
}

impl Tunnel {
  /// Turns the CONNECT into the GET that opens a WebSocket on HTTP/1.1, so one route serves
  /// both. `None` leaves any other CONNECT, which carries no registry, as it is.
  pub(super) fn open(request: &mut Request) -> Option<Box<Self>> {
    request.extensions().get::<UpgradeRegistry>()?;
    let (upgrade, on_upgrade) = crate::upgrade::pending();
    request.extensions_mut().insert(on_upgrade);
    *request.method_mut() = Method::GET;
    let incoming = std::mem::take(request.body_mut());
    Some(Box::new(Self { incoming, upgrade }))
  }

  /// The answer to the CONNECT. A `101` hands the stream over and becomes a `200`; any other 2xx
  /// becomes a `405`, as the client would take it for an open WebSocket.
  pub(super) fn answer(self, mut response: Response) -> Response {
    let status = response.status();
    if status == StatusCode::SWITCHING_PROTOCOLS {
      let (outgoing, body) = TakoBody::channel();
      let stream = Stream {
        incoming: self.incoming,
        read: Bytes::new(),
        outgoing,
        queued: 0,
      };
      if (self.upgrade)
        .send(Upgraded::new(stream, Bytes::new()))
        .is_err()
      {
        return empty_status_response(StatusCode::SERVICE_UNAVAILABLE);
      }
      *response.status_mut() = StatusCode::OK;
      response.headers_mut().remove(header::CONTENT_LENGTH);
      *response.body_mut() = body;
    } else if status.is_success() {
      response = empty_status_response(StatusCode::METHOD_NOT_ALLOWED);
      (response.headers_mut()).insert(header::ALLOW, HeaderValue::from_static("GET"));
    }
    response
  }
}

/// The accepted stream: the request's body comes in, the response's goes out.
struct Stream {
  incoming: TakoBody,
  read: Bytes,
  outgoing: BodySender,
  queued: usize,
}

impl Stream {
  /// Room for a write; `waker` is woken when the connection takes bytes or drops the stream.
  fn room(&mut self, waker: &Waker) -> io::Result<usize> {
    self.queued -= self.outgoing.take_consumed(waker);
    if self.outgoing.is_abandoned() {
      return Err(io::ErrorKind::BrokenPipe.into());
    }
    Ok(WRITE_BUFFER.saturating_sub(self.queued))
  }

  /// A write that need not wait leaves no waker, so the connection wakes nobody for it.
  fn poll_room(&mut self, cx: &Context<'_>) -> Poll<io::Result<usize>> {
    let mut room = self.room(Waker::noop())?;
    if room == 0 {
      room = self.room(cx.waker())?;
    }
    if room == 0 {
      return Poll::Pending;
    }
    Poll::Ready(Ok(room))
  }
}

impl AsyncRead for Stream {
  fn poll_read(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
  ) -> Poll<io::Result<()>> {
    let this = self.get_mut();
    while this.read.is_empty() {
      match ready!(Pin::new(&mut this.incoming).poll_frame(cx)) {
        Some(Ok(frame)) => match frame.into_data() {
          Ok(data) => this.read = data,
          Err(_) => return Poll::Ready(Ok(())),
        },
        Some(Err(_)) => return Poll::Ready(Err(io::ErrorKind::ConnectionReset.into())),
        None => return Poll::Ready(Ok(())),
      }
    }
    let len = this.read.len().min(buf.remaining());
    buf.put_slice(&this.read[..len]);
    this.read.advance(len);
    Poll::Ready(Ok(()))
  }
}

impl AsyncWrite for Stream {
  fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
    let this = self.get_mut();
    let len = buf.len().min(ready!(this.poll_room(cx))?);
    this.outgoing.send_copy(&buf[..len]);
    this.queued += len;
    Poll::Ready(Ok(len))
  }

  fn poll_write_vectored(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    bufs: &[IoSlice<'_>],
  ) -> Poll<io::Result<usize>> {
    let this = self.get_mut();
    let mut room = ready!(this.poll_room(cx))?;
    let len = bufs.iter().map(|buf| buf.len()).sum::<usize>().min(room);
    let mut data = BytesMut::with_capacity(len);
    for buf in bufs {
      let part = buf.len().min(room);
      data.extend_from_slice(&buf[..part]);
      room -= part;
    }
    this.outgoing.send(data.freeze());
    this.queued += len;
    Poll::Ready(Ok(len))
  }

  fn is_write_vectored(&self) -> bool {
    true
  }

  fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
    Poll::Ready(Ok(()))
  }

  fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
    self.outgoing.finish(None);
    Poll::Ready(Ok(()))
  }
}

/// Dropping a socket closes it; without this, dropping the stream would report a failed body.
impl Drop for Stream {
  fn drop(&mut self) {
    self.outgoing.finish(None);
  }
}
