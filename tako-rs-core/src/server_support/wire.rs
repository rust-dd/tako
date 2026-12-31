//! Pieces the connection drivers share: vectored writes, timers and the end of a connection.

use std::collections::VecDeque;
use std::io;
use std::io::IoSlice;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::Wake;
use std::task::Waker;
use std::task::ready;
use std::time::Duration;
use std::time::Instant;

use bytes::Buf;
use bytes::Bytes;
use parking_lot::Mutex;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;

use super::date::http_date_bytes;

/// Bytes waiting for the socket before a connection stops reading.
#[cfg(feature = "http2")]
pub(crate) const WRITE_HIGH_WATER: usize = 1 << 20;
/// Response bytes waiting for the socket before a body is polled again.
pub(crate) const RESPONSE_BUFFER: usize = 256 << 10;
/// Loop turns per poll before yielding, so one busy connection cannot starve its worker.
pub(crate) const POLL_BUDGET: usize = 32;
pub(crate) const MAX_IOV: usize = 64;

/// Chunks queued for the socket, written vectored without copying them together.
#[derive(Debug, Default)]
pub(crate) struct Writer {
  queue: VecDeque<Bytes>,
  backlog: usize,
  unflushed: bool,
}

impl Writer {
  pub(crate) fn push(&mut self, chunk: Bytes) {
    if !chunk.is_empty() {
      self.backlog += chunk.len();
      self.queue.push_back(chunk);
      self.unflushed = true;
    }
  }

  pub(crate) fn backlog(&self) -> usize {
    self.backlog
  }

  /// Everything queued has been written and flushed.
  pub(crate) fn is_idle(&self) -> bool {
    self.queue.is_empty() && !self.unflushed
  }

  /// Writes as much as the socket takes; `Ok(true)` when some bytes went out.
  pub(crate) fn poll_write<S: AsyncWrite + Unpin>(
    &mut self,
    io: &mut S,
    cx: &mut Context<'_>,
  ) -> Poll<io::Result<bool>> {
    let mut wrote = false;
    while let Some(front) = self.queue.front() {
      // One buffer goes out with send(2): on Linux, writev(2) also passes through the VFS.
      let result = if self.queue.len() == 1 {
        Pin::new(&mut *io).poll_write(cx, front)
      } else {
        let mut slices = [IoSlice::new(&[]); MAX_IOV];
        let count = self.queue.len().min(MAX_IOV);
        for (slice, chunk) in slices.iter_mut().zip(&self.queue) {
          *slice = IoSlice::new(chunk);
        }
        Pin::new(&mut *io).poll_write_vectored(cx, &slices[..count])
      };
      let written = match result {
        Poll::Ready(result) => result?,
        Poll::Pending if wrote => return Poll::Ready(Ok(true)),
        Poll::Pending => return Poll::Pending,
      };
      if written == 0 {
        return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
      }
      wrote = true;
      self.backlog -= written;
      let mut left = written;
      while left > 0 {
        let Some(front) = self.queue.front_mut() else {
          break;
        };
        if front.len() <= left {
          left -= front.len();
          self.queue.pop_front();
        } else {
          front.advance(left);
          left = 0;
        }
      }
    }
    if self.unflushed {
      ready!(Pin::new(io).poll_flush(cx))?;
      self.unflushed = false;
    }
    Poll::Ready(Ok(wrote))
  }
}

/// A repeating timer on the runtime's sleep future. The timer holds its own waker, which
/// marks the alarm before waking the connection, so a busy connection does not poll it.
pub(crate) struct Tick {
  period: Duration,
  deadline: Instant,
  timer: crate::rt::Sleep,
  alarm: Arc<Alarm>,
  waker: Waker,
  /// The connection's waker as the alarm last saw it.
  task: Option<Waker>,
  armed: bool,
}

#[derive(Default)]
struct Alarm {
  rung: AtomicBool,
  task: Mutex<Option<Waker>>,
}

impl Wake for Alarm {
  fn wake(self: Arc<Self>) {
    self.wake_by_ref();
  }

  fn wake_by_ref(self: &Arc<Self>) {
    self.rung.store(true, Ordering::Release);
    if let Some(task) = self.task.lock().as_ref() {
      task.wake_by_ref();
    }
  }
}

/// Ticks fall on a grid of this fraction of their period, counted from one origin per process,
/// so the ticks of every connection with that period fire together, not one wake-up apiece.
const TICK_GRID: u32 = 64;

fn on_grid(at: Instant, period: Duration) -> Instant {
  static ORIGIN: OnceLock<Instant> = OnceLock::new();
  let origin = *ORIGIN.get_or_init(crate::rt::now);
  let grid = (period / TICK_GRID).as_nanos().max(1);
  let Some(offset) = at.checked_duration_since(origin) else {
    return at;
  };
  let steps = offset.as_nanos().div_ceil(grid);
  let snapped = u64::try_from(steps * grid).unwrap_or(u64::MAX);
  origin + Duration::from_nanos(snapped)
}

impl Tick {
  pub(crate) fn new(period: Duration) -> Self {
    let alarm = Arc::<Alarm>::default();
    let deadline = on_grid(crate::rt::now() + period, period);
    Self {
      period,
      deadline,
      timer: crate::rt::sleep_until(deadline),
      waker: Waker::from(Arc::clone(&alarm)),
      alarm,
      task: None,
      armed: false,
    }
  }

  /// Whether the period ended; the timer is armed again for the next one.
  pub(crate) fn fired(&mut self, cx: &Context<'_>) -> bool {
    if !self
      .task
      .as_ref()
      .is_some_and(|task| task.will_wake(cx.waker()))
    {
      *self.alarm.task.lock() = Some(cx.waker().clone());
      self.task = Some(cx.waker().clone());
    }
    if self.armed && !self.alarm.rung.load(Ordering::Acquire) {
      return false;
    }
    self.alarm.rung.store(false, Ordering::Relaxed);
    self.armed = true;
    let mut timer_cx = Context::from_waker(&self.waker);
    if self.timer.poll_deadline(&mut timer_cx).is_pending() {
      return false;
    }
    // From the last deadline, so the tick stays on its grid; a late one skips what it missed.
    let now = crate::rt::now();
    self.deadline += self.period;
    if self.deadline <= now {
      self.deadline = on_grid(now + self.period, self.period);
    }
    self.timer.reset(self.deadline);
    // A timer that is over by now keeps no waker, and the next period would never end.
    if self.timer.poll_deadline(&mut timer_cx).is_ready() {
      self.waker.wake_by_ref();
    }
    true
  }
}

/// An idle deadline checked on a half-timeout tick, so no request reads the clock.
pub(crate) struct Idle {
  tick: Tick,
  busy: bool,
  quiet_ticks: u8,
}

impl Idle {
  pub(crate) fn new(timeout: Duration) -> Self {
    Self {
      tick: Tick::new(timeout / 2),
      busy: false,
      quiet_ticks: 0,
    }
  }

  /// Something happened that keeps the connection alive.
  pub(crate) fn touch(&mut self) {
    self.busy = true;
  }

  /// Whether a whole tick passed without activity, and none came since.
  #[cfg(feature = "http2")]
  pub(crate) fn is_quiet(&self) -> bool {
    self.quiet_ticks > 0 && !self.busy
  }

  /// Whether the connection has been idle for 1 to 1.5 times the timeout: two quiet ticks in a
  /// row. `active` says whether work is still in progress.
  pub(crate) fn expired(&mut self, cx: &Context<'_>, active: bool) -> bool {
    while self.tick.fired(cx) {
      if self.busy || active {
        self.quiet_ticks = 0;
      } else {
        self.quiet_ticks += 1;
      }
      self.busy = false;
      if self.quiet_ticks >= 2 {
        return true;
      }
    }
    false
  }
}

/// Half send timeouts in a row without a byte that cut a response off: 1 to 1.5 timeouts.
pub const STALLED: u8 = 3;

/// How long a client has taken nothing of the bytes that wait for it.
pub(crate) struct Stall {
  half: Option<Duration>,
  /// Runs while bytes wait, and to its next end after that: a download waits again and again.
  tick: Option<Box<Tick>>,
  quiet: u8,
}

impl Stall {
  pub(crate) fn new(timeout: Option<Duration>) -> Self {
    Self {
      half: timeout.map(|timeout| timeout / 2),
      tick: None,
      quiet: 0,
    }
  }

  /// The client took some bytes.
  pub(crate) fn moved(&mut self) {
    self.quiet = 0;
  }

  /// No byte waits for the client.
  pub(crate) fn rest(&mut self, cx: &Context<'_>) {
    self.quiet = 0;
    if self.tick.as_mut().is_some_and(|tick| tick.fired(cx)) {
      self.tick = None;
    }
  }

  /// While bytes wait: whether half a timeout ended since the last call.
  pub(crate) fn ticked(&mut self, cx: &Context<'_>) -> bool {
    let Some(half) = self.half else {
      return false;
    };
    let mut ticked = false;
    let tick = self.tick.get_or_insert_with(|| Box::new(Tick::new(half)));
    while tick.fired(cx) {
      ticked = true;
      self.quiet = self.quiet.saturating_add(1);
    }
    ticked
  }

  pub(crate) fn is_over(&self) -> bool {
    self.quiet >= STALLED
  }
}

/// One `Date` value per poll: reading the clock can be a syscall on virtual machines.
#[derive(Debug, Default)]
pub(crate) struct PollDate(Option<[u8; 29]>);

impl PollDate {
  pub(crate) fn reset(&mut self) {
    self.0 = None;
  }

  pub(crate) fn get(&mut self) -> &[u8; 29] {
    self.0.get_or_insert_with(http_date_bytes)
  }
}

/// How long a closing connection waits for more input, and how long it lingers at most.
pub(crate) const LINGER_QUIET: Duration = Duration::from_millis(200);
const LINGER_MAX: Duration = Duration::from_secs(2);
/// The same for a peer that owes an answer, which takes it a round trip.
pub(crate) const ANSWER_QUIET: Duration = Duration::from_secs(1);
const ANSWER_MAX: Duration = Duration::from_secs(5);
/// Input a connection closing on a protocol error drops at most: a peer that keeps sending past
/// it is flooding, and reading on at full speed only grows its receive buffer.
const LINGER_BYTES: usize = 64 << 10;

/// Closes a connection without a reset. Dropping a socket that still has unread input makes the
/// kernel send RST, which the peer reports as an error, so this sends FIN and then reads and
/// drops input until the peer closes, goes quiet for `LINGER_QUIET`, or `LINGER_MAX` passes.
#[derive(Default)]
pub(crate) struct Linger {
  shut: bool,
  capped: bool,
  answer: bool,
  dropped: usize,
  quiet: Option<crate::rt::Sleep>,
  until: Option<std::time::Instant>,
}

impl Linger {
  /// Also stops once `LINGER_BYTES` were dropped, for a peer that broke the protocol or a limit.
  pub(crate) fn cap(&mut self) {
    self.capped = true;
  }

  /// Waits longer, for a peer that has to answer before it closes.
  #[cfg(feature = "ws")]
  pub(crate) fn expect_answer(&mut self) {
    self.answer = true;
  }

  pub(crate) fn poll<S: AsyncRead + AsyncWrite + Unpin>(
    &mut self,
    io: &mut S,
    cx: &mut Context<'_>,
  ) -> Poll<io::Result<()>> {
    if !self.shut {
      // A failed shutdown changes nothing: every response is already written.
      if ready!(Pin::new(&mut *io).poll_shutdown(cx)).is_err() {
        return Poll::Ready(Ok(()));
      }
      self.shut = true;
    }
    let now = crate::rt::now();
    let (quiet, max) = if self.answer {
      (ANSWER_QUIET, ANSWER_MAX)
    } else {
      (LINGER_QUIET, LINGER_MAX)
    };
    let until = *self.until.get_or_insert(now + max);
    let mut scratch = [0u8; 2048];
    loop {
      let mut buf = ReadBuf::new(&mut scratch);
      match Pin::new(&mut *io).poll_read(cx, &mut buf) {
        Poll::Ready(Ok(())) if buf.filled().is_empty() => return Poll::Ready(Ok(())),
        Poll::Ready(Ok(())) => {
          self.dropped += buf.filled().len();
          if self.capped && self.dropped > LINGER_BYTES {
            return Poll::Ready(Ok(()));
          }
          self.quiet = None;
        }
        Poll::Ready(Err(_)) => return Poll::Ready(Ok(())),
        Poll::Pending => break,
      }
    }
    let timer = self
      .quiet
      .get_or_insert_with(|| crate::rt::sleep_until((now + quiet).min(until)));
    timer.poll_deadline(cx).map(|()| Ok(()))
  }
}
