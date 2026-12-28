//! Request counts, latencies and response sizes.

use std::collections::HashMap;
use std::sync::Arc;

use prometheus::Histogram;
use prometheus::HistogramOpts;
use prometheus::HistogramVec;
use prometheus::core::Collector;
use prometheus::core::Desc;
use prometheus::proto;
use tako_rs_core::router::Completed;
use tako_rs_core::router::EndedStream;

use super::super::counts::Counts;
use super::super::counts::Thread;
use super::super::jobs::DEFAULT_JOB_BUCKETS_SEC;
use super::super::recorder::method_label;
use super::super::recorder::outcome_label;
use super::super::recorder::route_label;
use super::super::recorder::status_label;

const LABELS: [&str; 3] = ["method", "route", "status"];

#[derive(Clone)]
pub(super) struct Requests(Arc<Inner>);

struct Inner {
  total: Desc,
  by_route: Desc,
  duration: Desc,
  in_progress: Desc,
  bytes: Desc,
  streaming: Desc,
  streams: HistogramVec,
  /// Upper bounds of the latency buckets in seconds; one more bucket has none.
  bounds: Vec<f64>,
  counts: Counts<Latency>,
}

struct Latency {
  micros: u64,
  buckets: Box<[u64]>,
  /// Of response bodies.
  bytes: u64,
}

impl Latency {
  fn new(bounds: usize) -> Self {
    Self {
      micros: 0,
      buckets: vec![0; bounds + 1].into(),
      bytes: 0,
    }
  }
}

impl Requests {
  /// Panics if the buckets are not in ascending order.
  pub(super) fn new(buckets: Vec<f64>) -> Self {
    let describe = |name: &str, help: &str, labels: &[&str]| {
      let labels = labels.iter().copied().map(String::from).collect();
      Desc::new(name.into(), help.into(), labels, HashMap::new()).expect("valid metric names")
    };
    Self(Arc::new(Inner {
      total: describe(
        "tako_http_requests_total",
        "Total HTTP requests completed",
        &LABELS,
      ),
      by_route: describe(
        "tako_route_requests_total",
        "Total route-level HTTP requests completed",
        &LABELS,
      ),
      duration: describe(
        "tako_http_request_duration_seconds",
        "End-to-end HTTP request duration",
        &LABELS,
      ),
      in_progress: describe(
        "tako_http_requests_in_progress",
        "HTTP requests whose answer is not ready yet",
        &[],
      ),
      bytes: describe(
        "tako_http_response_body_bytes_total",
        "Bytes of HTTP response bodies",
        &LABELS,
      ),
      streaming: describe(
        "tako_http_response_streams_in_progress",
        "Streamed HTTP response bodies that have not ended yet",
        &[],
      ),
      streams: HistogramVec::new(
        HistogramOpts::new(
          "tako_http_response_stream_duration_seconds",
          "Time from an HTTP request until its streamed response body ended",
        )
        .buckets(DEFAULT_JOB_BUCKETS_SEC.to_vec()),
        &["method", "route", "outcome"],
      )
      .expect("valid metric"),
      bounds: checked_bounds(buckets),
      counts: Counts::default(),
    }))
  }

  pub(super) fn start(&self) {
    self.0.counts.start();
  }

  pub(super) fn record(&self, request: &Completed<'_>) {
    let bounds = &self.0.bounds;
    let micros = request.elapsed.as_micros() as u64;
    let seconds = seconds(micros);
    let bucket = bounds.iter().position(|bound| seconds <= *bound);
    let new = || Latency::new(bounds.len());
    self.0.counts.record(request, new, |latency| {
      latency.buckets[bucket.unwrap_or(bounds.len())] += 1;
      latency.micros += micros;
      latency.bytes += request.body.unwrap_or(0);
    });
  }

  pub(super) fn record_stream(&self, stream: &EndedStream<'_>) {
    let new = || Latency::new(self.0.bounds.len());
    (self.0.counts).record_stream(stream, new, |series| series.bytes += stream.end.bytes);
    let labels = [
      method_label(stream.method, stream.route),
      route_label(stream.route),
      outcome_label(stream.end.outcome),
    ];
    (self.0.streams.with_label_values(&labels)).observe(stream.elapsed.as_secs_f64());
  }
}

/// The bounds as the `prometheus` crate would use them: checked, without a last infinite one, and
/// its defaults for none.
fn checked_bounds(buckets: Vec<f64>) -> Vec<f64> {
  let options = HistogramOpts::new("bounds", "bounds").buckets(buckets);
  let histogram = Histogram::with_opts(options).expect("latency buckets must be ascending");
  let families = histogram.collect();
  let buckets = families[0].get_metric()[0].get_histogram().get_bucket();
  buckets.iter().map(proto::Bucket::upper_bound).collect()
}

fn seconds(micros: u64) -> f64 {
  micros as f64 / 1_000_000.0
}

impl Collector for Requests {
  fn desc(&self) -> Vec<&Desc> {
    let mut all = self.0.streams.desc();
    all.extend([
      &self.0.total,
      &self.0.by_route,
      &self.0.duration,
      &self.0.in_progress,
      &self.0.bytes,
      &self.0.streaming,
    ]);
    all
  }

  fn collect(&self) -> Vec<proto::MetricFamily> {
    let mut sum = Thread::default();
    self.0.counts.for_each_thread(|thread| {
      for (route, series) in thread.iter_mut() {
        let new = || Latency::new(self.0.bounds.len());
        let one = &series.value;
        sum.update(route, &series.method, series.status, new, |all| {
          all.micros += one.micros;
          all.bytes += one.bytes;
          for (all, one) in all.buckets.iter_mut().zip(&one.buckets) {
            *all += one;
          }
        });
      }
    });
    let (mut total, mut by_route) = (Vec::new(), Vec::new());
    let (mut duration, mut bytes) = (Vec::new(), Vec::new());
    for (route, series) in sum.iter_mut() {
      let status = status_label(series.status);
      let labels = [&*series.method, route_label(route), &status];
      let labels = (LABELS.iter().zip(labels)).map(|(name, value)| {
        let mut pair = proto::LabelPair::default();
        pair.set_name((*name).into());
        pair.set_value(value.into());
        pair
      });
      let metric = proto::Metric::from_label(labels.collect());

      let histogram = self.0.histogram(&series.value);
      let count = counted(&metric, histogram.get_sample_count());
      bytes.push(counted(&metric, series.value.bytes));
      if route.is_some() {
        by_route.push(count.clone());
      }
      total.push(count);

      let mut latency = metric;
      latency.set_histogram(histogram);
      duration.push(latency);
    }
    let mut families = vec![
      family(&self.0.total, proto::MetricType::COUNTER, total),
      family(&self.0.by_route, proto::MetricType::COUNTER, by_route),
      family(&self.0.duration, proto::MetricType::HISTOGRAM, duration),
      family(
        &self.0.in_progress,
        proto::MetricType::GAUGE,
        gauge(self.0.counts.active()),
      ),
      family(&self.0.bytes, proto::MetricType::COUNTER, bytes),
      family(
        &self.0.streaming,
        proto::MetricType::GAUGE,
        gauge(self.0.counts.streams()),
      ),
    ];
    families.extend(self.0.streams.collect());
    families
  }
}

impl Inner {
  fn histogram(&self, latency: &Latency) -> proto::Histogram {
    let mut count = 0;
    let buckets = self.bounds.iter().zip(&latency.buckets).map(|(bound, n)| {
      count += n;
      let mut bucket = proto::Bucket::default();
      bucket.set_upper_bound(*bound);
      bucket.set_cumulative_count(count);
      bucket
    });
    let mut histogram = proto::Histogram::default();
    histogram.set_bucket(buckets.collect());
    histogram.set_sample_count(latency.buckets.iter().sum());
    histogram.set_sample_sum(seconds(latency.micros));
    histogram
  }
}

fn counted(metric: &proto::Metric, count: u64) -> proto::Metric {
  let mut counter = proto::Counter::default();
  counter.set_value(count as f64);
  let mut metric = metric.clone();
  metric.set_counter(counter);
  metric
}

fn gauge(value: i64) -> Vec<proto::Metric> {
  let mut gauge = proto::Gauge::default();
  gauge.set_value(value as f64);
  let mut metric = proto::Metric::default();
  metric.set_gauge(gauge);
  vec![metric]
}

fn family(
  desc: &Desc,
  kind: proto::MetricType,
  metrics: Vec<proto::Metric>,
) -> proto::MetricFamily {
  let mut family = proto::MetricFamily::default();
  family.set_name(desc.fq_name.clone());
  family.set_help(desc.help.clone());
  family.set_field_type(kind);
  family.set_metric(metrics);
  family
}
