//! The request bodies one HTTP/2 connection is still feeding or whose handler still reads them.

use tako_rs_proto::h2::conn::Connection;
use tako_rs_proto::h2::conn::StreamMap;

use super::wakes::Key;
use super::wakes::KeyWake;
use super::wakes::Wakes;
use crate::body::BodySender;

struct Upload {
  sender: BodySender,
  /// Fires when the handler reads from the body or drops it.
  wake: KeyWake,
}

#[derive(Default)]
pub(super) struct Uploads {
  open: StreamMap<Upload>,
}

impl Uploads {
  pub(super) fn is_empty(&self) -> bool {
    self.open.is_empty()
  }

  pub(super) fn insert(&mut self, wakes: &Wakes, stream_id: u32, sender: BodySender) {
    let wake = wakes.waker(Key::Upload(stream_id));
    sender.take_consumed(wake.arm());
    self.open.insert(stream_id, Upload { sender, wake });
  }

  pub(super) fn get(&self, stream_id: u32) -> Option<&BodySender> {
    self.open.get(&stream_id).map(|upload| &upload.sender)
  }

  pub(super) fn remove(&mut self, stream_id: u32) -> Option<BodySender> {
    self.open.remove(&stream_id).map(|upload| upload.sender)
  }

  /// Fails every body that is not complete.
  pub(super) fn clear(&mut self) {
    self.open = StreamMap::default();
  }

  /// Returns what the handler read to flow control. A body nobody holds any more, neither the
  /// handler nor a response streaming from it, stops the rest of the upload.
  pub(super) fn woken(&mut self, stream_id: u32, engine: &mut Connection) {
    let Some(upload) = self.open.get(&stream_id) else {
      return;
    };
    let consumed = upload.sender.take_consumed(upload.wake.arm());
    if consumed > 0 {
      engine.release(stream_id, consumed);
    }
    if upload.sender.is_abandoned() {
      engine.stop_receiving(stream_id);
      self.open.remove(&stream_id);
    }
  }
}
