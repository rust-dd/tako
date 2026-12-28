use std::time::Duration;

use bytes::Bytes;
use memchr::memchr2;
use memchr::memchr2_iter;

/// One event frame; line breaks in `event` and `id` become spaces, while `data` and `comment`
/// span one field per line.
#[derive(Debug, Clone, Default)]
pub struct SseEvent {
  pub data: Option<String>,
  pub event: Option<String>,
  /// Sent back by the client as `Last-Event-ID` when it reconnects.
  pub id: Option<String>,
  /// Reconnection delay in milliseconds.
  pub retry_ms: Option<u64>,
  /// Ignored by `EventSource`, which makes it a keepalive.
  pub comment: Option<String>,
}

impl SseEvent {
  pub fn data(d: impl Into<String>) -> Self {
    Self {
      data: Some(d.into()),
      ..Default::default()
    }
  }

  pub fn comment(c: impl Into<String>) -> Self {
    Self {
      comment: Some(c.into()),
      ..Default::default()
    }
  }

  pub fn retry(d: Duration) -> Self {
    Self {
      retry_ms: Some(d.as_millis() as u64),
      ..Default::default()
    }
  }

  pub fn event(mut self, e: impl Into<String>) -> Self {
    self.event = Some(e.into());
    self
  }

  pub fn id(mut self, i: impl Into<String>) -> Self {
    self.id = Some(i.into());
    self
  }

  /// The wire frame, ending in a blank line.
  pub fn encode(&self) -> Bytes {
    let retry = self.retry_ms.map(|ms| ms.to_string());
    let fields = [
      self.comment.as_deref().map(|text| Field::lines(": ", text)),
      self
        .event
        .as_deref()
        .map(|text| Field::line("event: ", text)),
      self.id.as_deref().map(|text| Field::line("id: ", text)),
      retry.as_deref().map(|text| Field::line("retry: ", text)),
      self.data.as_deref().map(|text| Field::lines(DATA, text)),
    ];
    frame(fields.iter().flatten())
  }
}

const DATA: &str = "data: ";

struct Field<'a> {
  name: &'static str,
  text: &'a [u8],
  breaks: usize,
  repeats: bool,
}

impl<'a> Field<'a> {
  /// CR and LF in `text` become spaces, so it cannot inject fields such as `id:`.
  fn line(name: &'static str, text: &'a str) -> Self {
    Self {
      repeats: false,
      ..Self::lines(name, text)
    }
  }

  /// Repeats the field for each line of `text`; a client ends a line at CRLF, LF or CR.
  fn lines(name: &'static str, text: &'a (impl AsRef<[u8]> + ?Sized)) -> Self {
    let text = text.as_ref();
    Self {
      name,
      text,
      breaks: memchr2_iter(b'\r', b'\n', text).count(),
      repeats: true,
    }
  }

  /// Exact unless a line of `text` ends in CRLF, and never too small.
  fn len(&self) -> usize {
    let repeats = if self.repeats { self.breaks } else { 0 };
    self.name.len() * (repeats + 1) + self.text.len() + 1
  }

  fn write(&self, frame: &mut Vec<u8>) {
    let name = self.name.as_bytes();
    frame.extend_from_slice(name);
    if self.breaks == 0 {
      frame.extend_from_slice(self.text);
    } else if self.repeats {
      let mut rest = self.text;
      while let Some(end) = memchr2(b'\r', b'\n', rest) {
        frame.extend_from_slice(&rest[..end]);
        frame.push(b'\n');
        frame.extend_from_slice(name);
        let crlf = rest[end..].strip_prefix(b"\r\n");
        rest = crlf.unwrap_or(&rest[end + 1..]);
      }
      frame.extend_from_slice(rest);
    } else {
      frame.extend(self.text.iter().map(|byte| match byte {
        b'\r' | b'\n' => b' ',
        byte => *byte,
      }));
    }
    frame.push(b'\n');
  }
}

fn frame<'a>(fields: impl Iterator<Item = &'a Field<'a>> + Clone) -> Bytes {
  let len = fields.clone().map(Field::len).sum::<usize>() + 1;
  let mut frame = Vec::with_capacity(len);
  fields.for_each(|field| field.write(&mut frame));
  frame.push(b'\n');
  Bytes::from(frame)
}

/// An encoded event whose clones share its bytes, so that an event sent to many clients is
/// encoded once.
///
/// Bytes and text convert into an event that has them as its data, one field per line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame(pub(super) Bytes);

impl SseFrame {
  /// Sends `frame` as it is. It has to be made of whole lines and end in a blank one, and any
  /// text in it can start fields and events of its own.
  pub fn encoded(frame: impl Into<Bytes>) -> Self {
    Self(frame.into())
  }
}

impl From<SseEvent> for SseFrame {
  fn from(event: SseEvent) -> Self {
    Self(event.encode())
  }
}

impl From<Bytes> for SseFrame {
  fn from(data: Bytes) -> Self {
    Self(frame([Field::lines(DATA, &data)].iter()))
  }
}

impl From<String> for SseFrame {
  fn from(data: String) -> Self {
    Self(frame([Field::lines(DATA, &data)].iter()))
  }
}

impl From<&str> for SseFrame {
  fn from(data: &str) -> Self {
    Self(frame([Field::lines(DATA, data)].iter()))
  }
}

#[cfg(test)]
mod tests {
  use super::SseEvent;

  #[test]
  fn event_and_id_strip_crlf() {
    let frame = SseEvent::data("payload")
      .event("legit\nid: hostile")
      .id("a\r\nb")
      .encode();
    let s = std::str::from_utf8(&frame).unwrap();
    assert!(
      s.contains("event: legit id: hostile\n"),
      "expected sanitized event line, got: {s:?}"
    );
    assert!(
      s.contains("id: a  b\n"),
      "expected sanitized id line, got: {s:?}"
    );
    assert!(!s.contains('\r'));
  }
}
