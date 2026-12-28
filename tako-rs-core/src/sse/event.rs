use std::time::Duration;

use bytes::Bytes;

/// One event frame; newlines in `event` and `id` become spaces, while `data` and `comment`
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
    let mut len = 0;
    self.write(retry.as_deref(), |part| len += part.len());
    let mut frame = Vec::with_capacity(len);
    self.write(retry.as_deref(), |part| {
      frame.extend_from_slice(part.as_bytes());
    });
    Bytes::from(frame)
  }

  fn write(&self, retry: Option<&str>, mut put: impl FnMut(&str)) {
    if let Some(comment) = &self.comment {
      put_lines(": ", comment, &mut put);
    }
    if let Some(event) = &self.event {
      put_line("event: ", event, &mut put);
    }
    if let Some(id) = &self.id {
      put_line("id: ", id, &mut put);
    }
    if let Some(retry) = retry {
      put_line("retry: ", retry, &mut put);
    }
    if let Some(data) = &self.data {
      put_lines("data: ", data, &mut put);
    }
    put("\n");
  }
}

/// CR and LF become spaces, so a single-line field cannot inject fields such as `id:`.
fn put_line(name: &str, text: &str, put: &mut impl FnMut(&str)) {
  put(name);
  for (i, part) in text.split(['\n', '\r']).enumerate() {
    if i > 0 {
      put(" ");
    }
    put(part);
  }
  put("\n");
}

/// One field per line of `text`, without its CRs.
fn put_lines(name: &str, text: &str, put: &mut impl FnMut(&str)) {
  for line in text.split('\n') {
    put(name);
    line.split('\r').for_each(&mut *put);
    put("\n");
  }
}

/// An encoded [`SseEvent`] whose clones share its bytes, so that an event sent to many clients
/// is encoded once; [`Sse::events`](super::Sse::events) takes either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame(pub(super) Bytes);

impl From<SseEvent> for SseFrame {
  fn from(event: SseEvent) -> Self {
    Self(event.encode())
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
