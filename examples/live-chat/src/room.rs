use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use tako::sse::SseEvent;
use tako::sse::SseFrame;
use tako::ws::Message;
use tokio::sync::watch;

/// How many messages a room keeps for those who come later or fall behind.
const KEPT: usize = 200;

/// The rooms by name. They are fixed, so that nobody can fill the memory with new ones.
#[derive(Clone)]
pub struct Rooms(Arc<HashMap<&'static str, Room>>);

impl Rooms {
  pub fn new(names: impl IntoIterator<Item = &'static str>) -> Self {
    let rooms = names.into_iter().map(|name| (name, Room::default()));
    Self(Arc::new(rooms.collect()))
  }

  pub fn get(&self, name: &str) -> Option<Room> {
    self.0.get(name).cloned()
  }
}

/// A message in the form of both protocols. Its clones share the bytes.
#[derive(Clone)]
pub struct Said {
  id: u64,
  pub message: Message,
  pub event: SseFrame,
}

#[derive(Clone, Default)]
pub struct Room(Arc<Inner>);

#[derive(Default)]
struct Inner {
  said: Mutex<VecDeque<Said>>,
  last: watch::Sender<u64>,
}

impl Room {
  fn lock(&self) -> MutexGuard<'_, VecDeque<Said>> {
    self.0.said.lock().unwrap_or_else(PoisonError::into_inner)
  }

  pub fn say(&self, name: &str, text: &str) {
    let mut said = self.lock();
    let id = *self.0.last.borrow() + 1;
    let json = serde_json::json!({ "id": id, "name": name, "text": text }).to_string();
    if said.len() == KEPT {
      said.pop_front();
    }
    said.push_back(Said {
      id,
      message: Message::text(json.clone()),
      event: SseEvent::data(json).id(id.to_string()).into(),
    });
    self.0.last.send_replace(id);
  }

  /// Reads on after the message with the id `seen`; 0 starts with the oldest one kept.
  pub fn reader(&self, seen: u64) -> Reader {
    let last = self.0.last.subscribe();
    // An id from before a restart says nothing about this room.
    let seen = if seen > *last.borrow() { 0 } else { seen };
    Reader {
      room: self.clone(),
      seen,
      last,
    }
  }
}

pub struct Reader {
  room: Room,
  seen: u64,
  last: watch::Receiver<u64>,
}

impl Reader {
  /// Waits for messages and takes all there are, so a slow reader gets more at once instead of
  /// holding up the room.
  pub async fn next(&mut self) -> Vec<Said> {
    let seen = self.seen;
    // The room holds the sender, so the wait cannot fail.
    let _ = self.last.wait_for(|last| *last > seen).await;
    let said = self.room.lock();
    let new = said.iter().filter(|said| said.id > seen).cloned();
    let new = new.collect::<Vec<_>>();
    self.seen = new.last().map_or(seen, |said| said.id);
    new
  }
}
