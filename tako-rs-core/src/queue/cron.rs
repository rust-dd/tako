//! Pushes jobs to a [`Queue`] on a cron schedule.

use std::error::Error;
use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use croner::Cron;
use croner::parser::CronParser;
use croner::parser::Seconds;
use croner::parser::Year;
use jiff::SignedDuration;
use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::EnqueueError;
use super::PushOptions;
use super::Queue;
use super::QueueError;

/// The longest sleep. Timers stand still while a machine is suspended, and clocks get set.
const LOOK: Duration = Duration::from_secs(30);
/// How long the store keeps the key of an occurrence, for processes whose clocks differ.
const ONCE_FOR: Duration = Duration::from_secs(3600);

/// Pushes the same job each time a cron schedule fires. Every process that runs one pushes,
/// unless it is told to push [`once_per_store`](Self::once_per_store).
pub struct CronScheduler {
  schedule: Cron,
  name: String,
  payload: Bytes,
  queue: Queue,
  options: PushOptions,
  /// Begins the keys of the occurrences, if each is to be pushed once.
  key: Option<String>,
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
      .build()
      .parse(&abbreviate_names(expression))
      .map_err(CronParseError)?;
    Ok(Self {
      schedule,
      name: name.into(),
      payload: payload.into(),
      queue,
      options: PushOptions::default(),
      key: None,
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

  /// Pushes each occurrence once, even if several processes run this schedule on one store,
  /// which then keeps a key for each of them for an hour. It replaces the key in the options.
  #[must_use]
  pub fn once_per_store(mut self) -> Self {
    let schedule = [self.expression.as_bytes(), &self.payload].concat();
    self.key = Some(format!("cron-{:016x}", fnv1a(&schedule)));
    self
  }

  fn options_at(&self, occurrence: Timestamp) -> PushOptions {
    let options = self.options.clone();
    match &self.key {
      Some(key) => options
        .dedup_key(format!("{key}-{}", occurrence.as_second()))
        .dedup_for(ONCE_FOR),
      None => options,
    }
  }

  fn next_after(&self, after: Timestamp) -> Option<Timestamp> {
    self
      .schedule
      .find_next_occurrence(&after.to_zoned_datetime(TimeZone::UTC), false)
      .ok()
      .map(|next| next.timestamp())
  }

  /// Pushes at every fire time until the schedule runs out or the queue shuts down; drop the
  /// future to stop it.
  ///
  /// An occurrence that could not be pushed is logged and dropped. Those that pass during a push
  /// that waits are skipped, and of those that pass while the machine is suspended, the first is
  /// pushed late.
  pub async fn run(self) {
    let mut from = Timestamp::now();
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
      let options = self.options_at(next);
      let pushed = (self.queue).push_json(&self.name, self.payload.clone(), options);
      match pushed.await {
        Ok(_) => {}
        Err(EnqueueError::Queue(QueueError::Shutdown)) => return,
        Err(error) => tracing::error!(
          queue = %self.name,
          scheduled_at = %next,
          %error,
          policy = "drop",
          "cron enqueue failed; dropping scheduled occurrence"
        ),
      }
      from = Timestamp::now().max(next);
    }
  }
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
