//! Cron scheduling for [`QueueBackend`] queues.

use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use croner::Cron;
use croner::parser::CronParser;
use croner::parser::Seconds;
use croner::parser::Year;
use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::backend::PushOptions;
use super::backend::QueueBackend;

/// Pushes the same payload to one queue each time a cron schedule fires.
pub struct CronScheduler {
  schedule: Cron,
  queue: String,
  payload: Arc<Vec<u8>>,
  backend: Arc<dyn QueueBackend>,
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
  pub fn new(
    expression: &str,
    queue: impl Into<String>,
    payload: Vec<u8>,
    backend: Arc<dyn QueueBackend>,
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
      queue: queue.into(),
      payload: Arc::new(payload),
      backend,
    })
  }

  fn next_after(&self, after: Timestamp) -> Option<Timestamp> {
    self
      .schedule
      .find_next_occurrence(&after.to_zoned_datetime(TimeZone::UTC), false)
      .ok()
      .map(|next| next.timestamp())
  }

  /// Pushes at every fire time until the schedule runs out; drop the future to stop it.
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
      #[cfg(not(feature = "compio"))]
      tokio::time::sleep(wait).await;
      #[cfg(feature = "compio")]
      compio::time::sleep(wait).await;
      if let Err(error) = self
        .backend
        .push(&self.queue, self.payload.as_slice(), PushOptions::default())
        .await
      {
        tracing::error!(
          queue = %self.queue,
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
