//! The jobs of a queue in Postgres. Each operation is one statement, so none of them can be
//! half done, and all times are those of the database.

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use deadpool_postgres::Config;
use deadpool_postgres::Pool;
use deadpool_postgres::Runtime;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use tako::queue::backend::BackendError;
use tako::queue::backend::JobId;
use tako::queue::backend::Lease;
use tako::queue::backend::PushOptions;
use tako::queue::backend::Pushed;
use tako::queue::backend::QueueBackend;
use tako::queue::backend::ReservedJob;
use tokio_postgres::NoTls;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

const PUSH: &str = "SELECT job, duplicate FROM push_job($1, $2, $3, $4, $5,
  $6::float8 * interval '1 second', $7::float8 * interval '1 second')";

/// Skips the rows that another worker is taking. A job whose lease ran out is due again.
const RESERVE: &str = "WITH next AS (
    SELECT id, due, leased FROM jobs
    WHERE queue = ANY($1) AND NOT dead AND due <= now()
    ORDER BY due, id LIMIT 1 FOR UPDATE SKIP LOCKED
  )
  UPDATE jobs SET leased = true, generation = generation + 1,
    lost = lost + next.leased::integer, due = now() + $2::float8 * interval '1 second'
  FROM next WHERE jobs.id = next.id
  RETURNING jobs.id, generation, queue, payload, header_names, header_values, attempt, lost,
    extract(epoch FROM now() - next.due)::float8 AS waited";

/// What every change to a leased job begins or ends with.
macro_rules! held {
  ($change:literal) => {
    concat!(
      $change,
      " WHERE id = $1 AND generation = $2 AND leased AND due > now() RETURNING id"
    )
  };
}

const EXTEND: &str = held!("UPDATE jobs SET due = now() + $3::float8 * interval '1 second'");
const COMPLETE: &str = held!("DELETE FROM jobs");
const RETRY: &str = held!(
  "UPDATE jobs SET leased = false, attempt = attempt + 1, error = $4,
    due = now() + $3::float8 * interval '1 second'"
);
const RELEASE: &str = held!("UPDATE jobs SET leased = false, due = now()");
const DEAD_LETTER: &str = held!("UPDATE jobs SET leased = false, dead = true, error = $3");

/// Longer than any statement here takes.
const TIMEOUT: Duration = Duration::from_secs(10);

pub struct PostgresJobs {
  pool: Pool,
}

impl PostgresJobs {
  /// Creates the tables if they are missing.
  pub async fn connect(url: &str) -> anyhow::Result<Self> {
    let mut config = Config::new();
    config.url = Some(url.to_owned());
    let pool = config.create_pool(Some(Runtime::Tokio1), NoTls)?;
    let client = pool.get().await?;
    client.batch_execute(include_str!("schema.sql")).await?;
    Ok(Self { pool })
  }

  async fn row(
    &self,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
  ) -> Result<Option<Row>, BackendError> {
    let work = async {
      let client = self.pool.get().await.map_err(BackendError::unavailable)?;
      let statement = client.prepare_cached(sql).await;
      let statement = statement.map_err(BackendError::unavailable)?;
      let row = client.query_opt(&statement, params).await;
      row.map_err(|error| match error.as_db_error() {
        // The database refused the statement, so it has changed nothing.
        Some(_) => BackendError::unavailable(error),
        None => BackendError::uncertain(error),
      })
    };
    let answer = tokio::time::timeout(TIMEOUT, work).await;
    answer.unwrap_or_else(|elapsed| Err(BackendError::uncertain(elapsed)))
  }

  /// Runs one of the statements that change a job only for the worker that holds it.
  async fn change(
    &self,
    sql: &str,
    held: &Lease,
    values: &[&(dyn ToSql + Sync)],
  ) -> Result<(), BackendError> {
    let (id, generation) = (held.id.get() as i64, held.generation as i64);
    let mut params = Vec::<&(dyn ToSql + Sync)>::from([&id as _, &generation as _]);
    params.extend_from_slice(values);
    let row = self.row(sql, &params).await?;
    row.map(drop).ok_or(BackendError::LeaseLost)
  }
}

/// Postgres has no zero bytes in its text.
fn text(error: &str) -> String {
  error.replace('\0', "\u{FFFD}")
}

fn headers(row: &Row) -> HeaderMap {
  let names = row.get::<_, Vec<&str>>("header_names");
  let values = row.get::<_, Vec<&[u8]>>("header_values");
  let pairs = names.into_iter().zip(values).filter_map(|(name, value)| {
    let name = HeaderName::try_from(name).ok()?;
    Some((name, HeaderValue::from_bytes(value).ok()?))
  });
  let mut headers = HeaderMap::new();
  for (name, value) in pairs {
    headers.append(name, value);
  }
  headers
}

#[async_trait]
impl QueueBackend for PostgresJobs {
  async fn push(
    &self,
    queue: &str,
    payload: Bytes,
    options: PushOptions,
  ) -> Result<Pushed, BackendError> {
    let (names, values) = (options.headers.iter())
      .map(|(name, value)| (name.as_str(), value.as_bytes()))
      .unzip::<_, _, Vec<_>, Vec<_>>();
    let dedup_for = options.dedup_for.map(|time| time.as_secs_f64());
    let delay = options.delay.unwrap_or_default().as_secs_f64();
    let params: [&(dyn ToSql + Sync); 7] = [
      &queue,
      &&payload[..],
      &names,
      &values,
      &options.dedup_key,
      &dedup_for,
      &delay,
    ];
    let row = self.row(PUSH, &params).await?;
    let row = row.ok_or_else(|| BackendError::uncertain("no answer to a push"))?;
    let id = JobId::new(row.get::<_, i64>("job") as u128);
    Ok(match row.get::<_, bool>("duplicate") {
      true => Pushed::Duplicate(id),
      false => Pushed::New(id),
    })
  }

  async fn reserve(
    &self,
    queues: &[String],
    lease: Duration,
  ) -> Result<Option<ReservedJob>, BackendError> {
    let row = self.row(RESERVE, &[&queues, &lease.as_secs_f64()]).await?;
    Ok(row.map(|row| {
      let lease = Lease {
        id: JobId::new(row.get::<_, i64>("id") as u128),
        generation: row.get::<_, i64>("generation") as u64,
      };
      let payload = Bytes::copy_from_slice(row.get("payload"));
      let mut job = ReservedJob::new(lease, row.get::<_, String>("queue"), payload);
      job.headers = headers(&row).into();
      job.attempt = row.get::<_, i32>("attempt") as u32;
      job.lost = row.get::<_, i32>("lost") as u32;
      job.waited = Duration::try_from_secs_f64(row.get("waited")).ok();
      job
    }))
  }

  async fn extend(&self, held: &Lease, lease: Duration) -> Result<(), BackendError> {
    (self.change(EXTEND, held, &[&lease.as_secs_f64()])).await
  }

  async fn complete(&self, held: &Lease) -> Result<(), BackendError> {
    self.change(COMPLETE, held, &[]).await
  }

  async fn retry(&self, held: &Lease, delay: Duration, error: &str) -> Result<(), BackendError> {
    let values: [&(dyn ToSql + Sync); 2] = [&delay.as_secs_f64(), &text(error)];
    self.change(RETRY, held, &values).await
  }

  async fn release(&self, held: &Lease) -> Result<(), BackendError> {
    self.change(RELEASE, held, &[]).await
  }

  async fn dead_letter(&self, held: &Lease, error: &str) -> Result<(), BackendError> {
    self.change(DEAD_LETTER, held, &[&text(error)]).await
  }
}
