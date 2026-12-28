//! Pushes jobs to a [`Queue`] on a cron schedule.

use std::error::Error;
use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use croner::Cron;
use croner::parser::CronParser;
use croner::parser::Seconds;
use croner::parser::Year;
use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::EnqueueError;
use super::Queue;
use super::QueueError;

/// Pushes the same job each time a cron schedule fires. Every process that runs one pushes.
pub struct CronScheduler {
  schedule: Cron,
  name: String,
  payload: Bytes,
  queue: Queue,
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
    })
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
  /// Each occurrence gets one enqueue attempt. Failures are logged with the queue and
  /// scheduled time, then dropped without retry; later occurrences still run.
  /// This avoids duplicating a job when a backend error leaves its acceptance uncertain.
  pub async fn run(self) {
    loop {
      let Some(next) = self.next_after(Timestamp::now()) else {
        return;
      };
      let wait =
        Duration::try_from(next.duration_since(Timestamp::now())).unwrap_or(Duration::ZERO);
      crate::rt::sleep(wait).await;
      let pushed = self.queue.push_json(&self.name, self.payload.clone()).await;
      if let Err(EnqueueError::Queue(QueueError::Shutdown)) = pushed {
        return;
      }
      if let Err(error) = pushed {
        tracing::error!(
          queue = %self.name,
          scheduled_at = %next,
          %error,
          policy = "drop",
          "cron enqueue failed; dropping scheduled occurrence"
        );
      }
    }
  }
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
