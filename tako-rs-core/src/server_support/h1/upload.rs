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
/// The most one read of a body asks for.
const LARGEST_READ: usize = 64 << 10;

/// The request body still on its way in.
pub(super) enum Upload {
  Done,
  Feeding {
    decoder: BodyDecoder,
    sender: BodySender,
    queued: usize,
    /// The largest piece the last read brought.
    piece: usize,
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
  pub failed: Option<Failure>,
}

/// Why a body cannot be read to its end.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Failure {
  /// The handler left more of it unread than the connection skips.
  Unread,
  /// Its framing is malformed or oversized.
  Malformed,
}

impl Upload {
  pub(super) fn is_done(&self) -> bool {
    matches!(self, Self::Done)
  }

  /// How much the next read asks for: twice the last piece, as the pieces a handler keeps pin
  /// the blocks they were read into.
  pub(super) fn next_read(&self) -> usize {
    let Self::Feeding { decoder, piece, .. } = self else {
      return 0;
    };
    let left = decoder.remaining().unwrap_or(u64::MAX);
    ((2 * piece).min(LARGEST_READ) as u64).min(left) as usize
  }

  /// The handler let go of a body whose declared rest is more than the connection skips.
  pub(super) fn abandoned_beyond_drain(&self) -> bool {
    match self {
      Self::Feeding {
        decoder, sender, ..
      } => sender.is_abandoned() && beyond_drain(decoder),
      _ => false,
    }
  }

  /// Moves body from `read` to the handler, or past it once the handler let go.
  pub(super) fn feed(&mut self, read: &mut BytesMut, cx: &Context<'_>) -> Fed {
    let mut fed = Fed::default();
    let mut largest = 0;
    loop {
      match self {
        Self::Done => return fed,
        Self::Feeding {
          decoder,
          sender,
          queued,
          piece,
        } => {
          *queued = queued.saturating_sub(sender.take_consumed(cx.waker()));
          if sender.is_abandoned() {
            if beyond_drain(decoder) {
              return self.end(fed, Some(Failure::Unread));
            }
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
              largest = data.len().max(largest);
              *piece = largest;
              sender.send(data);
              fed.progress = true;
            }
            Ok(Decoded::Trailers(fields)) => {
              sender.finish(Some(request::trailers(fields)));
              return self.end(fed, None);
            }
            Ok(Decoded::End) => {
              sender.finish(None);
              return self.end(fed, None);
            }
            Ok(Decoded::NeedMore) => {
              fed.needs_input = true;
              return fed;
            }
            // Dropping the sender fails the body for the handler.
            Err(_) => return self.end(fed, Some(Failure::Malformed)),
          }
        }
        Self::Discarding { decoder, budget } => match decoder.decode(read) {
          Ok(Decoded::Data(data)) if data.len() <= *budget => {
            *budget -= data.len();
            fed.progress = true;
          }
          Ok(Decoded::Data(_)) => return self.end(fed, Some(Failure::Unread)),
          Err(_) => return self.end(fed, Some(Failure::Malformed)),
          Ok(Decoded::Trailers(_) | Decoded::End) => return self.end(fed, None),
          Ok(Decoded::NeedMore) => {
            fed.needs_input = true;
            return fed;
          }
        },
      }
    }
  }

  fn end(&mut self, mut fed: Fed, failed: Option<Failure>) -> Fed {
    *self = Self::Done;
    fed.progress = true;
    fed.failed = failed;
    fed
  }
}

fn beyond_drain(decoder: &BodyDecoder) -> bool {
  decoder
    .remaining()
    .is_some_and(|left| left > DRAIN_LIMIT as u64)
}
