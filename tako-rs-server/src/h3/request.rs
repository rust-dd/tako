use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::Relaxed;
use std::task::Waker;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use futures_util::future::AbortHandle;
use http::HeaderMap;
use http::Version;
use quinn_proto::ReadError;
use quinn_proto::StreamId;
use tako_rs_core::body::BodySender;
use tako_rs_core::body::TakoBody;
use tako_rs_core::router::Mode;
use tako_rs_core::server_support::build_request;
use tako_rs_core::server_support::respond;
use tako_rs_core::types::Response;
use tako_rs_proto::fields::RequestHead;
use tako_rs_proto::h3::Code;
use tako_rs_proto::h3::conn::Error;
use tako_rs_proto::h3::conn::Event;
use tako_rs_proto::h3::conn::RequestStream;

use super::conn::Core;
use super::conn::Ctx;
use super::handlers::Started;
use super::response::Out;
use super::response::Progress;
use super::varint;
use crate::quic::Quic;

#[cfg(feature = "webtransport")]
mod connect;

/// Request body bytes handed to a handler and not read yet, before the stream stops reading
/// and QUIC flow control holds the client back.
const UPLOAD_WINDOW: usize = 64 << 10;
/// What the requests of a connection get of that together. Past it, each one still gets its
/// first `UPLOAD_SHARE` bytes, so none waits for the handler of another.
const UPLOADS: usize = 1 << 20;
const UPLOAD_SHARE: usize = 16 << 10;

/// How long a client may take to end a request that already has its response.
pub(super) const ENDING: Duration = Duration::from_secs(1);

/// One request stream: the request coming in and the response going out.
pub(super) struct Exchange {
  recv: RequestStream,
  /// More request bytes may arrive.
  reading: bool,
  ending: Option<Ending>,
  upload: Option<Upload>,
  handler: Option<AbortHandle>,
  out: Option<Out>,
  responded: bool,
  /// The connection knows that the handler is behind.
  behind: bool,
  /// The stream's waker, made once a body or upload has to wait.
  waker: Option<Waker>,
  #[cfg(feature = "webtransport")]
  wt: connect::Wt,
}

/// The rest of a request that has its response: read and dropped for a while, as clients that
/// have yet to end it would take `STOP_SENDING` for a failure.
struct Ending {
  until: Instant,
  room: usize,
}

struct Upload {
  sender: BodySender,
  unread: usize,
  /// What the connection's uploads have unread together.
  all: Arc<AtomicUsize>,
  /// The client sent all of it.
  ended: bool,
}

impl Upload {
  fn send(&mut self, data: &[u8]) {
    self.unread += data.len();
    self.all.fetch_add(data.len(), Relaxed);
    self.sender.send_copy(data);
  }

  fn finish(&mut self, trailers: Option<HeaderMap>) {
    self.ended = true;
    self.sender.finish(trailers);
  }

  /// Takes note of what the handler read; `waker` is woken when it reads on.
  fn settle(&mut self, waker: &Waker) {
    let read = self.sender.take_consumed(waker).min(self.unread);
    self.unread -= read;
    self.all.fetch_sub(read, Relaxed);
  }

  /// What the handler gets before it reads on.
  fn room(&self) -> usize {
    let left = UPLOADS.saturating_sub(self.all.load(Relaxed));
    let most = (self.unread + left).clamp(UPLOAD_SHARE, UPLOAD_WINDOW);
    most.saturating_sub(self.unread)
  }
}

impl Drop for Upload {
  fn drop(&mut self) {
    self.all.fetch_sub(self.unread, Relaxed);
  }
}

/// How a read of the QUIC stream ended.
enum End {
  Open,
  Fin,
  Reset,
}

impl Exchange {
  pub(super) fn new(recv: RequestStream) -> Self {
    Self {
      recv,
      reading: true,
      ending: None,
      upload: None,
      handler: None,
      out: None,
      responded: false,
      behind: false,
      waker: None,
      #[cfg(feature = "webtransport")]
      wt: connect::Wt::None,
    }
  }

  /// Nothing more to read, write or wait for.
  pub(super) fn is_done(&self) -> bool {
    !self.reading && self.responded && self.handler.is_none()
  }

  /// A handler or a response is still in progress, which a draining connection waits for.
  pub(super) fn is_busy(&self) -> bool {
    self.handler.is_some() || self.out.is_some()
  }

  /// Tells the connection whether the handler leaves request bytes in QUIC.
  pub(super) fn note_behind(&mut self, quic: &mut Quic) {
    let behind = self.upload.as_ref();
    let behind = behind.is_some_and(|upload| !upload.ended && upload.room() == 0);
    quic.note_behind(&mut self.behind, behind);
  }

  /// Drops the handler, the upload and the response; the connection is going away.
  pub(super) fn abort(&mut self) {
    if let Some(handler) = self.handler.take() {
      handler.abort();
    }
    self.upload = None;
    self.out = None;
  }

  /// Reads what the stream holds and acts on it; `Err` is a connection error.
  pub(super) fn read<M: Mode>(
    &mut self,
    core: &mut Core<M>,
    id: StreamId,
    ctx: &mut Ctx<'_, '_, M>,
  ) -> Result<(), Code> {
    if let Some(upload) = &mut self.upload {
      upload.settle(self.waker.as_ref().expect("an upload has a waker"));
      if upload.ended && upload.unread == 0 {
        self.upload = None;
      }
    }
    if !self.reading {
      return Ok(());
    }
    if self.ending.is_some() {
      self.skip(core, id);
      return Ok(());
    }
    let mut room = usize::MAX;
    if let Some(upload) = &mut self.upload {
      // An upload nobody reads is drained until the response is complete, so clients that fail
      // a request on STOP_SENDING before its response get the response first.
      if upload.sender.is_abandoned() && self.responded {
        self.await_end(core, id, ctx.now);
        return Ok(());
      }
      room = upload.room();
      if room == 0 {
        // The bytes wait in QUIC; that the client gave up does not.
        if !matches!(core.quic.recv_stream(id).received_reset(), Ok(None)) {
          self.cancel(core, id);
        }
        return Ok(());
      }
    }
    let mut events = std::mem::take(&mut ctx.scratch.events);
    let result = self.pull(core, id, room, &mut events, ctx);
    events.clear();
    ctx.scratch.events = events;
    result
  }

  fn pull<M: Mode>(
    &mut self,
    core: &mut Core<M>,
    id: StreamId,
    room: usize,
    events: &mut Vec<Event>,
    ctx: &mut Ctx<'_, '_, M>,
  ) -> Result<(), Code> {
    let mut end = End::Open;
    let mut failure = None;
    let mut taken = 0;
    match core.quic.recv_stream(id).read(true) {
      Ok(mut chunks) => {
        while taken < room && failure.is_none() && !self.is_handed_off() {
          match chunks.next(usize::MAX) {
            Ok(Some(chunk)) => {
              taken += chunk.bytes.len();
              let mut input = chunk.bytes;
              loop {
                match self.recv.recv(&mut core.h3, &mut input) {
                  #[cfg(feature = "webtransport")]
                  Ok(Some(Event::WebTransport { session_id })) => {
                    let rest = std::mem::take(&mut input);
                    self.wt = connect::Wt::Handoff(super::wt::Handoff { session_id, rest });
                    break;
                  }
                  Ok(Some(event)) => events.push(event),
                  Ok(None) => break,
                  Err(error) => {
                    failure = Some(error);
                    break;
                  }
                }
              }
            }
            Ok(None) => {
              end = End::Fin;
              break;
            }
            Err(ReadError::Blocked) => break,
            Err(ReadError::Reset(_)) => {
              end = End::Reset;
              break;
            }
          }
        }
        let _ = chunks.finalize();
      }
      Err(_) => end = End::Reset,
    }
    core.quic.read(taken);
    if let Some(error) = failure {
      return self.fail(core, id, error, ctx);
    }
    match end {
      End::Open => {}
      End::Reset => {
        self.cancel(core, id);
        return Ok(());
      }
      End::Fin => {
        self.reading = false;
        if let Err(error) = self.recv.finish(&mut core.h3) {
          return self.fail(core, id, error, ctx);
        }
      }
    }
    self.dispatch(core, id, events, matches!(end, End::Fin), ctx);
    Ok(())
  }

  fn dispatch<M: Mode>(
    &mut self,
    core: &mut Core<M>,
    id: StreamId,
    events: &mut Vec<Event>,
    fin: bool,
    ctx: &mut Ctx<'_, '_, M>,
  ) {
    // A streamed body's handler starts after the rest of the batch is in its channel.
    let mut deferred = None;
    let mut events = events.drain(..);
    while let Some(event) = events.next() {
      match event {
        Event::Head(head) => {
          // A body that came whole with its head skips the channel.
          let body = match events.as_slice() {
            [] if fin => TakoBody::empty(),
            [Event::Data(_)] if fin => match events.next() {
              Some(Event::Data(data)) => TakoBody::from(Bytes::copy_from_slice(&data)),
              _ => unreachable!("matched one Data event"),
            },
            _ => {
              deferred = Some((head, self.upload(core, id, ctx)));
              continue;
            }
          };
          self.start(core, id, head, body, ctx);
        }
        #[cfg(feature = "webtransport")]
        Event::Data(data) if matches!(self.wt, connect::Wt::Connect(_)) => {
          if let connect::Wt::Connect(capsules) = &mut self.wt {
            capsules.extend_from_slice(&data);
          }
        }
        Event::Data(data) => {
          if let Some(upload) = &mut self.upload {
            upload.send(&data);
          }
        }
        Event::Trailers(fields) => {
          if let Some(upload) = &mut self.upload {
            upload.finish(Some(fields));
          }
        }
        Event::WebTransport { .. } => {}
      }
    }
    drop(events);
    if fin
      && let Some(upload) = &mut self.upload
      && !upload.ended
    {
      upload.finish(None);
    }
    if let Some((head, body)) = deferred {
      self.start(core, id, head, body, ctx);
    }
  }

  fn upload<M: Mode>(
    &mut self,
    core: &mut Core<M>,
    id: StreamId,
    ctx: &mut Ctx<'_, '_, M>,
  ) -> TakoBody {
    let (sender, body) = TakoBody::channel();
    let waker = self
      .waker
      .get_or_insert_with(|| ctx.ready.waker(ctx.key, id));
    let _ = sender.take_consumed(waker);
    self.upload = Some(Upload {
      sender,
      unread: 0,
      all: Arc::clone(core.uploads.get_or_insert_default()),
      ended: false,
    });
    body
  }

  fn start<M: Mode>(
    &mut self,
    core: &mut Core<M>,
    id: StreamId,
    head: RequestHead,
    body: TakoBody,
    ctx: &mut Ctx<'_, '_, M>,
  ) {
    #[cfg(feature = "webtransport")]
    let offer = Self::offer(core, &head);
    let request = build_request(head, body, Version::HTTP_3);
    #[cfg(feature = "webtransport")]
    let mut request = request;
    #[cfg(feature = "webtransport")]
    if let Some(slot) = offer {
      request.extensions_mut().insert(slot.clone());
      self.wt = connect::Wt::Offer(slot);
    }
    let (router, info) = (&core.router, &core.info);
    let answer = || respond(router, request, info);
    match ctx.handlers.start(ctx.key, id, answer, ctx.cx) {
      Started::Done(response) => self.respond(core, id, response, ctx),
      Started::Running(handle) => self.handler = Some(handle),
    }
  }

  /// Sends the handler's response.
  pub(super) fn respond<M: Mode>(
    &mut self,
    core: &mut Core<M>,
    id: StreamId,
    response: Response,
    ctx: &mut Ctx<'_, '_, M>,
  ) {
    self.handler = None;
    #[cfg(feature = "webtransport")]
    let (response, open) = self.accept(core, response, ctx.tasks.is_local());
    let out = Out::new(response, &mut ctx.scratch.buf, &mut ctx.scratch.date);
    #[cfg(feature = "webtransport")]
    let out = if open { out.keep_open() } else { out };
    self.drive(core, id, out, ctx);
  }

  /// The stream's waker fired: its body has a frame or its upload was read.
  pub(super) fn wake<M: Mode>(
    &mut self,
    core: &mut Core<M>,
    id: StreamId,
    ctx: &mut Ctx<'_, '_, M>,
  ) -> Result<(), Code> {
    self.writable(core, id, ctx);
    self.read(core, id, ctx)
  }

  pub(super) fn writable<M: Mode>(
    &mut self,
    core: &mut Core<M>,
    id: StreamId,
    ctx: &mut Ctx<'_, '_, M>,
  ) {
    if let Some(out) = self.out.take() {
      self.drive(core, id, out, ctx);
    }
  }

  fn drive<M: Mode>(
    &mut self,
    core: &mut Core<M>,
    id: StreamId,
    mut out: Out,
    ctx: &mut Ctx<'_, '_, M>,
  ) {
    let (ready, key) = (ctx.ready, ctx.key);
    let progress = out.drive(
      &mut core.quic,
      id,
      &mut ctx.scratch.buf,
      &mut self.waker,
      || ready.waker(key, id),
    );
    match progress {
      Progress::Waiting => self.out = Some(out),
      Progress::Done | Progress::Failed => {
        self.responded = true;
        // RFC 9114, section 4.1: a complete response may stop an upload nobody reads. A
        // session's CONNECT stream reads on, for the client's close.
        if !self.is_session()
          && self
            .upload
            .as_ref()
            .is_none_or(|upload| upload.sender.is_abandoned())
        {
          self.await_end(core, id, ctx.now);
        }
      }
    }
  }

  /// Has the client end the request, which nobody reads anymore.
  fn await_end<M: Mode>(&mut self, core: &mut Core<M>, id: StreamId, now: Instant) {
    self.upload = None;
    if self.reading {
      let until = now + ENDING;
      self.ending = Some(Ending {
        until,
        room: UPLOAD_WINDOW,
      });
      core.ending.get_or_insert(until);
      self.skip(core, id);
    }
  }

  /// Drops what came of a request nobody reads.
  fn skip<M: Mode>(&mut self, core: &mut Core<M>, id: StreamId) {
    let Some(ending) = &mut self.ending else {
      return;
    };
    let mut skipped = 0;
    let mut open = true;
    if let Ok(mut chunks) = core.quic.recv_stream(id).read(true) {
      while open && skipped <= ending.room {
        match chunks.next(usize::MAX) {
          Ok(Some(chunk)) => skipped += chunk.bytes.len(),
          Err(ReadError::Blocked) => break,
          Ok(None) | Err(ReadError::Reset(_)) => open = false,
        }
      }
      let _ = chunks.finalize();
    } else {
      open = false;
    }
    core.quic.read(skipped);
    if !open {
      self.reading = false;
    } else if skipped > ending.room {
      self.stop_reading(core, id, Code::H3_NO_ERROR);
    } else {
      ending.room -= skipped;
    }
  }

  /// Stops a request whose client did not end it in time; else, when that will be.
  pub(super) fn ending<M: Mode>(
    &mut self,
    core: &mut Core<M>,
    id: StreamId,
    now: Instant,
  ) -> Option<Instant> {
    let until = self.ending.as_ref().filter(|_| self.reading)?.until;
    if until > now {
      return Some(until);
    }
    self.stop_reading(core, id, Code::H3_NO_ERROR);
    None
  }

  /// The peer sent `STOP_SENDING`, which reset our side of the stream.
  pub(super) fn stopped<M: Mode>(&mut self, core: &mut Core<M>, id: StreamId) {
    self.abort();
    self.responded = true;
    self.stop_reading(core, id, Code::H3_REQUEST_CANCELLED);
  }

  /// The peer reset the request.
  fn cancel<M: Mode>(&mut self, core: &mut Core<M>, id: StreamId) {
    self.reading = false;
    self.abort();
    if !self.responded {
      self.responded = true;
      let _ = core
        .quic
        .send_stream(id)
        .reset(varint(Code::H3_REQUEST_CANCELLED));
    }
  }

  fn fail<M: Mode>(
    &mut self,
    core: &mut Core<M>,
    id: StreamId,
    error: Error,
    ctx: &mut Ctx<'_, '_, M>,
  ) -> Result<(), Code> {
    match error {
      Error::Connection(code) => return Err(code),
      Error::Stream(code) => self.reset(core, id, code),
      Error::HeadTooLarge => {
        self.stop_reading(core, id, Code::H3_NO_ERROR);
        let out = Out::status(431, &mut ctx.scratch.buf, &mut ctx.scratch.date);
        self.drive(core, id, out, ctx);
      }
    }
    Ok(())
  }

  fn reset<M: Mode>(&mut self, core: &mut Core<M>, id: StreamId, code: Code) {
    self.abort();
    self.responded = true;
    let _ = core.quic.send_stream(id).reset(varint(code));
    self.stop_reading(core, id, code);
  }

  fn stop_reading<M: Mode>(&mut self, core: &mut Core<M>, id: StreamId, code: Code) {
    self.upload = None;
    if std::mem::replace(&mut self.reading, false) {
      let _ = core.quic.recv_stream(id).stop(varint(code));
    }
  }
}

#[cfg(not(feature = "webtransport"))]
#[allow(
  clippy::unused_self,
  reason = "with WebTransport they read the stream's state"
)]
impl Exchange {
  /// The connection has to act on what this stream became.
  pub(super) fn has_news(&self) -> bool {
    false
  }

  fn is_handed_off(&self) -> bool {
    false
  }

  fn is_session(&self) -> bool {
    false
  }
}
