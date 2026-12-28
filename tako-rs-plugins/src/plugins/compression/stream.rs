//! A body compressed while it is sent.

use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use bytes::Bytes;
use http::HeaderMap;
use http_body::Body;
use http_body::Frame;
use pin_project_lite::pin_project;
use tako_rs_core::body::TakoBody;
use tako_rs_core::types::BoxError;

/// The most input that is coded in one go, and that waits for more before it is sent.
const PIECE: usize = 64 * 1024;

/// A coding that is fed piece by piece and appends to `out` what it has ready.
pub(super) trait Encode {
  fn write(&mut self, data: &[u8], out: &mut Vec<u8>) -> std::io::Result<()>;

  /// Ends where a client can decode all that was written so far.
  fn flush(&mut self, out: &mut Vec<u8>) -> std::io::Result<()>;

  /// Ends the coding; nothing is called afterwards.
  fn finish(&mut self, out: &mut Vec<u8>) -> std::io::Result<()>;
}

/// `body` coded by `encoder`. Frames that are ready at once are coded together, and what was
/// coded is sent as soon as the body has nothing ready.
pub(super) fn encode<B, E>(body: B, encoder: E) -> TakoBody
where
  B: Body<Data = Bytes, Error = BoxError> + Send + 'static,
  E: Encode + Send + 'static,
{
  TakoBody::new(Encoded {
    body,
    encoder: Some(encoder),
    rest: Bytes::new(),
    waiting: 0,
    out: Vec::new(),
    trailers: None,
    failed: None,
  })
}

pin_project! {
  struct Encoded<B, E> {
    #[pin]
    body: B,
    // Gone with the end of the body, and the memory it takes with it.
    encoder: Option<E>,
    // What is left of the last frame.
    rest: Bytes,
    // How much went in since the last flush.
    waiting: usize,
    out: Vec<u8>,
    trailers: Option<HeaderMap>,
    failed: Option<BoxError>,
  }
}

impl<B, E> Body for Encoded<B, E>
where
  B: Body<Data = Bytes, Error = BoxError>,
  E: Encode,
{
  type Data = Bytes;
  type Error = BoxError;

  fn poll_frame(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
  ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
    let mut this = self.project();
    loop {
      let Some(encoder) = this.encoder.as_mut() else {
        if let Some(error) = this.failed.take() {
          return Poll::Ready(Some(Err(error)));
        }
        return Poll::Ready(this.trailers.take().map(|t| Ok(Frame::trailers(t))));
      };

      let coded = if this.rest.is_empty() {
        match this.body.as_mut().poll_frame(cx) {
          Poll::Ready(Some(Ok(frame))) => {
            match frame.into_data() {
              Ok(data) => *this.rest = data,
              Err(frame) => {
                if let Ok(trailers) = frame.into_trailers() {
                  this
                    .trailers
                    .get_or_insert_with(HeaderMap::new)
                    .extend(trailers);
                }
              }
            }
            continue;
          }
          Poll::Ready(Some(Err(error))) => {
            let coded = encoder.flush(this.out);
            *this.failed = Some(error);
            *this.encoder = None;
            coded
          }
          Poll::Ready(None) => {
            let coded = encoder.finish(this.out);
            *this.encoder = None;
            coded
          }
          Poll::Pending if *this.waiting == 0 => return Poll::Pending,
          Poll::Pending => {
            *this.waiting = 0;
            encoder.flush(this.out)
          }
        }
      } else {
        let piece = this
          .rest
          .split_to(this.rest.len().min(PIECE - *this.waiting));
        *this.waiting += piece.len();
        if this.out.capacity() == 0 {
          this.out.reserve(piece.len() / 2 + 64);
        }
        let coded = encoder.write(&piece, this.out);
        if *this.waiting < PIECE && coded.is_ok() {
          continue;
        }
        *this.waiting = 0;
        coded.and_then(|()| encoder.flush(this.out))
      };

      if let Err(error) = coded {
        *this.encoder = None;
        *this.trailers = None;
        *this.failed = None;
        return Poll::Ready(Some(Err(error.into())));
      }
      if !this.out.is_empty() {
        return Poll::Ready(Some(Ok(Frame::data(std::mem::take(this.out).into()))));
      }
    }
  }

  fn is_end_stream(&self) -> bool {
    self.encoder.is_none() && self.trailers.is_none() && self.failed.is_none()
  }
}
