use std::task::Context;

use bytes::BytesMut;
use tako_rs_proto::h1::BodyDecoder;
use tako_rs_proto::h1::Decoded;

use super::request;
use crate::body::BodySender;

/// Request body bytes a handler may leave unread before the connection stops reading.
const BODY_BUFFER: usize = 256 << 10;
/// Request body a handler did not read that is skipped to keep the connection; more closes it.
const DRAIN_LIMIT: usize = 256 << 10;

/// The request body still on its way in.
pub(super) enum Upload {
  Done,
  Feeding {
    decoder: BodyDecoder,
    sender: BodySender,
    queued: usize,
  },
  Discarding {
    decoder: BodyDecoder,
    budget: usize,
  },
}

/// What one [`Upload::feed`] did.
#[derive(Default)]
pub(super) struct Fed {
  pub progress: bool,
  /// The buffer ran dry before the body did.
  pub needs_input: bool,
  /// The body cannot be read to its end; the connection cannot carry another request.
  pub failed: bool,
}

impl Upload {
  pub(super) fn is_done(&self) -> bool {
    matches!(self, Self::Done)
  }

  /// Moves body from `read` to the handler, or past it once the handler let go.
  pub(super) fn feed(&mut self, read: &mut BytesMut, cx: &Context<'_>) -> Fed {
    let mut fed = Fed::default();
    loop {
      match self {
        Self::Done => return fed,
        Self::Feeding {
          decoder,
          sender,
          queued,
        } => {
          *queued = queued.saturating_sub(sender.take_consumed(cx.waker()));
          if sender.is_abandoned() {
            let decoder = decoder.clone();
            *self = Self::Discarding {
              decoder,
              budget: DRAIN_LIMIT,
            };
            continue;
          }
          if *queued >= BODY_BUFFER {
            return fed;
          }
          match decoder.decode(read) {
            Ok(Decoded::Data(data)) => {
              *queued += data.len();
              sender.send(data);
              fed.progress = true;
            }
            Ok(Decoded::Trailers(fields)) => {
              sender.finish(Some(request::headers(fields).unwrap_or_default()));
              return self.end(fed, false);
            }
            Ok(Decoded::End) => {
              sender.finish(None);
              return self.end(fed, false);
            }
            Ok(Decoded::NeedMore) => {
              fed.needs_input = true;
              return fed;
            }
            // Dropping the sender fails the body for the handler.
            Err(_) => return self.end(fed, true),
          }
        }
        Self::Discarding { decoder, budget } => match decoder.decode(read) {
          Ok(Decoded::Data(data)) if data.len() <= *budget => {
            *budget -= data.len();
            fed.progress = true;
          }
          Ok(Decoded::Data(_)) | Err(_) => return self.end(fed, true),
          Ok(Decoded::Trailers(_) | Decoded::End) => return self.end(fed, false),
          Ok(Decoded::NeedMore) => {
            fed.needs_input = true;
            return fed;
          }
        },
      }
    }
  }

  fn end(&mut self, mut fed: Fed, failed: bool) -> Fed {
    *self = Self::Done;
    fed.progress = true;
    fed.failed = failed;
    fed
  }
}
