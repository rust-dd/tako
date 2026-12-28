//! Pushes jobs to a [`Queue`] on a cron schedule.

use std::error::Error;
use std::fmt;
use std::time::Duration;
use std::time::SystemTime;

use bytes::Bytes;
use croner::Cron;
use croner::parser::CronParser;
use croner::parser::FixedTimeRule;
use croner::parser::Seconds;
use croner::parser::Year;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use jiff::SignedDuration;
use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::EnqueueError;
use super::Job;
use super::PushOptions;
use super::Queue;
use super::QueueError;

/// The longest sleep. Timers stand still while a machine is suspended, and clocks get set.
const LOOK: Duration = Duration::from_secs(30);
/// How late an occurrence with a key may be pushed, if [`CronScheduler::catch_up`] says no more.
const LATE: Duration = Duration::from_mins(30);
/// How much longer the store keeps the key, for processes whose clocks differ.
const SLACK: Duration = Duration::from_mins(30);
/// The time of the occurrence, in seconds since 1970.
const SCHEDULED_AT: HeaderName = HeaderName::from_static("tako-scheduled-at");

/// Pushes the same job each time a cron schedule fires. Every process that runs one pushes,
/// unless it is told to push [`once_per_store`](Self::once_per_store).
pub struct CronScheduler {
  schedule: Cron,
  name: String,
  payload: Bytes,
  queue: Queue,
  options: PushOptions,
  zone: TimeZone,
  once: bool,
  catch_up: Duration,
  expression: String,
}

/// A cron expression that [`CronScheduler::new`] could not parse.
#[derive(Debug)]
pub struct CronParseError(croner::CronError);

impl fmt::Display for CronParseError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "invalid cron expression: {}", self.0)
  }
}

impl Error for CronParseError {
  fn source(&self) -> Option<&(dyn Error + 'static)> {
    Some(&self.0)
  }
}

/// A name that [`CronScheduler::time_zone`] did not find, or time zone data that it could not read.
#[derive(Debug)]
pub struct TimeZoneError(jiff::Error);

impl fmt::Display for TimeZoneError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "invalid time zone: {}", self.0)
  }
}

impl Error for TimeZoneError {
  fn source(&self) -> Option<&(dyn Error + 'static)> {
    Some(&self.0)
  }
}

/// When a job that a [`CronScheduler`] pushed was due. It may have been pushed or run later.
pub fn scheduled_at(job: &Job) -> Option<SystemTime> {
  let seconds = job.headers.get(SCHEDULED_AT)?.to_str().ok()?;
  let seconds = seconds.parse::<u64>().ok()?;
  SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}

impl CronScheduler {
  /// Parses `sec min hour day-of-month month day-of-week [year]`, e.g. `"0 9 * * * *"`.
  /// Day-of-week 1 is Sunday; a restricted day-of-month and day-of-week must both match.
  /// The job goes to the handler registered for `name`, with `payload` as its JSON bytes.
  pub fn new(
    expression: &str,
    name: impl Into<String>,
    payload: impl Into<Bytes>,
    queue: Queue,
  ) -> Result<Self, CronParseError> {
    let schedule = CronParser::builder()
      .seconds(Seconds::Required)
      .year(Year::Optional)
      .dom_and_dow(true)
      .alternative_weekdays(true)
      .sloppy_ranges(true)
      .fixed_time_rule(FixedTimeRule::NoWildcard)
      .build()
      .parse(&abbreviate_names(expression))
      .map_err(CronParseError)?;
    Ok(Self {
      schedule,
      name: name.into(),
      payload: payload.into(),
      queue,
      options: PushOptions::default(),
      zone: TimeZone::UTC,
      once: false,
      catch_up: Duration::ZERO,
      expression: expression.to_owned(),
    })
  }

  /// Options for every push. With a key, an occurrence is skipped while the job of an earlier
  /// one waits, and with a wait, it is not dropped at once when the queue is full or its store
  /// is down.
  #[must_use]
  pub fn options(mut self, options: PushOptions) -> Self {
    self.options = options;
    self
  }

  /// The time zone of the schedule, such as `"Europe/Berlin"`; UTC by default.
  ///
  /// A time that the clocks skip in spring runs right after the change, and one that they repeat
  /// in autumn runs once. A schedule with a `*` or a step in its seconds, minutes or hours
  /// follows the clock instead: it runs in neither or in both of these hours.
  pub fn time_zone(mut self, name: &str) -> Result<Self, TimeZoneError> {
    self.zone = TimeZone::get(name).map_err(TimeZoneError)?;
    Ok(self)
  }

  /// Pushes each occurrence once, even if several processes run this schedule on one store,
  /// which then keeps a key for each of them for an hour. It replaces the key in the options.
  /// An occurrence that is more than half an hour late is skipped.
  #[must_use]
  pub fn once_per_store(mut self) -> Self {
    self.once = true;
    self
  }

  /// Pushes the last occurrence of this much time before the start too, unless the store knows
  /// that it was pushed. For a schedule that must not miss a restart of its process.
  ///
  /// Includes [`once_per_store`](Self::once_per_store), whose keys are then kept this much
  /// longer. A store in memory forgets them with its process, so each start pushes again.
  #[must_use]
  pub fn catch_up(mut self, time: Duration) -> Self {
    self.catch_up = time;
    self.once_per_store()
  }

  /// Begins the keys of the occurrences.
  fn key(&self) -> String {
    let zone = self.zone.iana_name().unwrap_or_default();
    let schedule = [self.expression.as_bytes(), zone.as_bytes(), &self.payload].concat();
    format!("cron-{:016x}", fnv1a(&schedule))
  }

  fn options_at(&self, occurrence: Timestamp, once: Option<(&str, Duration)>) -> PushOptions {
    let seconds = occurrence.as_second();
    let mut headers = HeaderMap::clone(&self.options.headers);
    headers.insert(SCHEDULED_AT, HeaderValue::from(seconds));
    let options = self.options.clone().headers(headers);
    match once {
      Some((key, late)) => options
        .dedup_key(format!("{key}-{seconds}"))
        .dedup_for(late.saturating_add(SLACK)),
      None => options,
    }
  }

  fn next_after(&self, after: Timestamp) -> Option<Timestamp> {
    self
      .schedule
      .find_next_occurrence(&after.to_zoned_datetime(self.zone.clone()), false)
      .ok()
      .map(|next| next.timestamp())
  }

  fn last_until(&self, time: Timestamp) -> Option<Timestamp> {
    self
      .schedule
      .find_previous_occurrence(&time.to_zoned_datetime(self.zone.clone()), true)
      .ok()
      .map(|last| last.timestamp())
  }

  /// Pushes at every fire time until the schedule runs out or the queue shuts down; drop the
  /// future to stop it.
  ///
  /// An occurrence that could not be pushed is logged and dropped. Those that pass during a push
  /// that waits are skipped, and of those that pass while the machine is suspended, the last is
  /// pushed late.
  pub async fn run(self) {
    let key = self.key();
    let late = self.catch_up.max(LATE);
    let once = self.once.then_some((key.as_str(), late));
    let mut from = start(Timestamp::now(), self.catch_up);
    loop {
      let Some(next) = self.next_after(from) else {
        return;
      };
      let now = Timestamp::now();
      if let Ok(wait) = Duration::try_from(next.duration_since(now))
        && !wait.is_zero()
      {
        crate::rt::sleep(wait.min(LOOK)).await;
        // The clock was set back, so what comes after `from` is too far away.
        if Timestamp::now().duration_since(from) < -SignedDuration::from_mins(1) {
          from = Timestamp::now();
        }
        continue;
      }
      let due = self.last_until(now).map_or(next, |last| last.max(next));
      let age = Duration::try_from(now.duration_since(due)).unwrap_or_default();
      if self.once && age > late {
        tracing::warn!(queue = %self.name, scheduled_at = %due, "skipping a cron occurrence that is too late");
        from = now;
        continue;
      }
      let options = self.options_at(due, once);
      let pushed = (self.queue).push_json(&self.name, self.payload.clone(), options);
      match pushed.await {
        Ok(_) => {}
        Err(EnqueueError::Queue(QueueError::Shutdown)) => return,
        Err(error) => tracing::error!(
          queue = %self.name,
          scheduled_at = %due,
          %error,
          policy = "drop",
          "cron enqueue failed; dropping scheduled occurrence"
        ),
      }
      from = Timestamp::now().max(due);
    }
  }
}

/// Where a schedule begins that catches up with the time before `now`.
fn start(now: Timestamp, catch_up: Duration) -> Timestamp {
  now
    .checked_sub(catch_up)
    .map_or(Timestamp::UNIX_EPOCH, |start| {
      start.max(Timestamp::UNIX_EPOCH)
    })
}

/// The same in every process and version, unlike the hashes of the standard library.
fn fnv1a(bytes: &[u8]) -> u64 {
  bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
    (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
  })
}

const FULL_NAMES: [(&str, &str); 20] = [
  ("sunday", "SUN"),
  ("monday", "MON"),
  ("tuesday", "TUE"),
  ("tues", "TUE"),
  ("wednesday", "WED"),
  ("thursday", "THU"),
  ("thurs", "THU"),
  ("friday", "FRI"),
  ("saturday", "SAT"),
  ("january", "JAN"),
  ("february", "FEB"),
  ("march", "MAR"),
  ("april", "APR"),
  ("june", "JUN"),
  ("july", "JUL"),
  ("august", "AUG"),
  ("september", "SEP"),
  ("october", "OCT"),
  ("november", "NOV"),
  ("december", "DEC"),
];

// croner only accepts three-letter names; 2.7 and earlier also took these spellings.
fn abbreviate_names(expression: &str) -> String {
  let mut out = String::with_capacity(expression.len());
  let mut rest = expression;
  while let Some(start) = rest.find(|c: char| c.is_ascii_alphabetic()) {
    out.push_str(&rest[..start]);
    rest = &rest[start..];
    let end = rest
      .find(|c: char| !c.is_ascii_alphabetic())
      .unwrap_or(rest.len());
    let word = &rest[..end];
    let short = FULL_NAMES
      .iter()
      .find(|(long, _)| word.eq_ignore_ascii_case(long))
      .map_or(word, |(_, short)| short);
    out.push_str(short);
    rest = &rest[end..];
  }
  out.push_str(rest);
  out
}
