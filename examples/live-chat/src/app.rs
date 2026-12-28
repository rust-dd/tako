use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream;
use http::HeaderValue;
use http::header::CONTENT_TYPE;
use serde::Deserialize;
use tako::StatusCode;
use tako::extractors::header_map::HeaderMap;
use tako::extractors::params::Params;
use tako::extractors::query::Query;
use tako::extractors::state::State;
use tako::extractors::validate::Validated;
use tako::responder::Responder;
use tako::router::Router;
use tako::server::DrainSignal;
use tako::sse::Sse;
use tako::sse::last_event_id;
use tako::types::Request;
use tako::ws::Message;
use tako::ws::WebSocket;
use tako::ws::WebSocketUpgrade;
use validator::Validate;

use crate::room::Reader;
use crate::room::Room;
use crate::room::Rooms;

const PING: Duration = Duration::from_secs(30);

#[derive(Deserialize, Validate)]
struct Join {
  #[validate(length(min = 1, max = 30))]
  name: String,
}

async fn join(
  State(rooms): State<Rooms>,
  Params(room): Params<String>,
  Validated(Query(join)): Validated<Query<Join>>,
  request: Request,
) -> Result<impl Responder, StatusCode> {
  let room = rooms.get(&room).ok_or(StatusCode::NOT_FOUND)?;
  Ok(
    WebSocketUpgrade::new(request, move |socket| chat(room, join.name, socket))
      .max_message_size(4096)
      .keep_alive(PING),
  )
}

async fn chat(room: Room, name: String, mut socket: WebSocket) {
  let mut reader = room.reader(0);
  loop {
    tokio::select! {
      message = socket.recv() => match message {
        Some(Ok(Message::Text(text))) => room.say(&name, text.as_str()),
        Some(Ok(_)) => {}
        _ => return,
      },
      new = reader.next() => for said in new {
        if socket.send(said.message).await.is_err() {
          return;
        }
      },
    }
  }
}

async fn follow(
  State(rooms): State<Rooms>,
  State(drain): State<DrainSignal>,
  Params(room): Params<String>,
  HeaderMap(headers): HeaderMap,
) -> Result<impl Responder, StatusCode> {
  let room = rooms.get(&room).ok_or(StatusCode::NOT_FOUND)?;
  let seen = last_event_id(&headers).and_then(|id| id.parse::<u64>().ok());
  let events = stream::unfold(room.reader(seen.unwrap_or(0)), |mut reader: Reader| async {
    let new = reader.next().await;
    Some((stream::iter(new.into_iter().map(|said| said.event)), reader))
  });
  Ok(Sse::new(events.flatten().take_until(drain.begun())).keep_alive(PING))
}

async fn page() -> impl Responder {
  let html = HeaderValue::from_static("text/html; charset=utf-8");
  ([(CONTENT_TYPE, html)], include_str!("page.html"))
}

/// Everything but the listener, so that a test can use the same router.
pub fn router(drain: DrainSignal) -> Router {
  let mut router = Router::new();
  router.with_state(Rooms::new(["lobby", "rust"]));
  router.with_state(drain);
  router.get("/", page);
  router.get("/rooms/{room}/chat", join);
  router.get("/rooms/{room}/events", follow);
  router
}
