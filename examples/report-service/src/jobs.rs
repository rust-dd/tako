use std::time::Duration;

use tako::queue::Job;
use tako::queue::JobEvent;
use tako::queue::Queue;
use tako::queue::QueueError;
use tako::queue::QueueLimits;
use tako::queue::RetryPolicy;

use crate::messages::State;
use crate::reports::Reports;

pub const WRITE: &str = "write-report";

/// The queue that writes the reports. Its jobs hold the id of one.
pub fn queue(reports: Reports) -> Queue {
  let limits = QueueLimits::new().max_jobs(1_000).max_dead_letters(100);
  let queue = Queue::builder()
    .workers(4)
    .retry(RetryPolicy::exponential(3, Duration::from_millis(200)))
    .limits(limits)
    .build();

  let written = reports.clone();
  queue.register(WRITE, move |job: Job| {
    let reports = written.clone();
    async move { write(&reports, &job.deserialize::<String>()?).await }
  });
  // The job can end in ways that its handler never sees, such as a panic or a shutdown.
  queue.observe(move |report| {
    if let JobEvent::DeadLetter { job, .. } = report.event
      && let Ok(id) = job.deserialize::<String>()
    {
      reports.change(&id, |report| {
        report.set_state(State::Failed);
        report.error.clone_from(&job.error);
      });
    }
  });
  queue
}

/// Goes on where an earlier run stopped, because a job can run more than once.
async fn write(reports: &Reports, id: &str) -> Result<(), QueueError> {
  let Some(report) = reports.watch(id).map(|report| report.borrow().clone()) else {
    return Ok(());
  };
  for page in report.pages_done + 1..=report.pages {
    write_page(id, page).await?;
    reports.change(id, |report| {
      report.set_state(State::Running);
      report.pages_done = page;
    });
  }
  reports.change(id, |report| report.set_state(State::Done));
  Ok(())
}

async fn write_page(id: &str, page: u32) -> Result<(), QueueError> {
  tokio::time::sleep(Duration::from_millis(100)).await;
  // Shows what a failure looks like.
  if id == "broken" && page == 3 {
    return Err(QueueError::HandlerError("page 3 has no data".into()));
  }
  Ok(())
}
