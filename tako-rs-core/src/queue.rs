//! Background job queue with retries, delayed and deduplicated jobs, a dead letter queue and
//! graceful shutdown. Jobs are kept in memory, or in a [`QueueBackend`](backend::QueueBackend).
//!
//! # Examples
//!
//! ```rust,no_run
//! use tako::queue::{Queue, RetryPolicy, Job};
//! use std::time::Duration;
//!
//! # async fn example() {
//! let queue = Queue::builder()
//!     .workers(4)
//!     .retry(RetryPolicy::exponential(3, Duration::from_secs(1)))
//!     .build();
//!
//! queue.register("send_email", |job: Job| async move {
//!     let to = job.deserialize::<String>()?;
//!     println!("Sending email to {to}");
//!     Ok(())
//! });
//!
//! queue.push("send_email", &"user@example.com").await.unwrap();
//! # }
//! ```

pub mod backend;
mod builder;
mod capacity;
#[cfg(feature = "queue-cron")]
#[cfg_attr(docsrs, doc(cfg(feature = "queue-cron")))]
pub mod cron;
mod enqueue;
mod error;
mod handle;
mod headers;
mod job;
mod lifecycle;
mod limits;
mod memory;
mod observe;
mod pending;
mod remote;
mod retention;
mod retry;
mod runtime;
#[cfg(feature = "signals")]
mod signals;
mod weak;
mod worker;

pub use backend::JobId;
pub use backend::PushOptions;
pub use builder::QueueBuilder;
pub use error::QueueError;
pub use handle::QueueHandle;
pub use handle::QueueRunError;
pub use handle::Unfinished;
pub use headers::JobHeaders;
pub use job::DeadJob;
pub use job::Job;
pub use limits::CapacityExceeded;
pub use limits::EnqueueError;
pub use limits::QueueLimits;
pub use observe::JobEvent;
pub use observe::JobReport;
pub use retry::RetryPolicy;
pub use runtime::Queue;
#[cfg(feature = "signals")]
pub(crate) use signals::emit_queue_signal;
#[cfg(feature = "signals")]
pub use signals::signal_ids;
pub use weak::WeakQueue;
