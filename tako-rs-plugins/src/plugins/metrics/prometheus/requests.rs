//! Request counts and latencies. Each thread counts what it serves, so that cores share nothing
//! until a scrape adds the threads up.

use std::collections::HashMap;
use std::sync::Arc;

use http::StatusCode;
use parking_lot::Mutex;
use prometheus::Histogram;
use prometheus::HistogramOpts;
use prometheus::core::Collector;
use prometheus::core::Desc;
use prometheus::proto;
use tako_rs_core::router::Completed;
use tako_rs_core::types::BuildHasher;
use thread_local::ThreadLocal;

use super::super::recorder::method_label;
use super::super::recorder::route_label;

const LABELS: [&str; 3] = ["method", "route", "status"];

#[derive(Clone)]
pub(super) struct Requests(Arc<Inner>);

struct Inner {
  total: Desc,
  by_route: Desc,
  duration: Desc,
  /// Upper bounds of the latency buckets in seconds; one more bucket has none.
  bounds: Vec<f64>,
  threads: ThreadLocal<Mutex<Counts>>,
}

#[derive(Default)]
struct Counts {
  routes: HashMap<Box<str>, Vec<Series>, BuildHasher>,
  unmatched: Vec<Series>,
}

struct Series {
  method: Box<str>,
  status: StatusCode,
  micros: u64,
  buckets: Box<[u64]>,
}

impl Requests {
  /// Panics if the buckets are not in ascending order.
  pub(super) fn new(buckets: Vec<f64>) -> Self {
    let describe = |name: &str, help: &str| {
      let labels = LABELS.map(String::from).to_vec();
      Desc::new(name.into(), help.into(), labels, HashMap::new()).expect("valid metric names")
    };
    Self(Arc::new(Inner {
      total: describe("tako_http_requests_total", "Total HTTP requests completed"),
      by_route: describe(
        "tako_route_requests_total",
        "Total route-level HTTP requests completed",
      ),
      duration: describe(
        "tako_http_request_duration_seconds",
        "End-to-end HTTP request duration",
      ),
      bounds: checked_bounds(buckets),
      threads: ThreadLocal::new(),
    }))
  }

  pub(super) fn record(&self, request: &Completed<'_>) {
    let bounds = &self.0.bounds;
    let micros = request.elapsed.as_micros() as u64;
    let seconds = seconds(micros);
    let bucket = bounds.iter().position(|bound| seconds <= *bound);
    let mut counts = self.0.threads.get_or_default().lock();
    let method = method_label(request);
    counts.update(
      request.route,
      method,
      request.status,
      bounds.len(),
      |series| {
        series.buckets[bucket.unwrap_or(bounds.len())] += 1;
        series.micros += micros;
      },
    );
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

impl Counts {
  fn update(
    &mut self,
    route: Option<&str>,
    method: &str,
    status: StatusCode,
    bounds: usize,
    update: impl FnOnce(&mut Series),
  ) {
    let list = match route {
      None => &mut self.unmatched,
      Some(route) => match self.routes.get_mut(route) {
        Some(list) => list,
        None => self.routes.entry(route.into()).or_default(),
      },
    };
    let known =
      (list.iter()).position(|series| series.status == status && *series.method == *method);
    let at = known.unwrap_or_else(|| {
      list.push(Series {
        method: method.into(),
        status,
        micros: 0,
        buckets: vec![0; bounds + 1].into(),
      });
      list.len() - 1
    });
    update(&mut list[at]);
  }

  fn iter(&self) -> impl Iterator<Item = (Option<&str>, &Series)> {
    let routes = (self.routes.iter())
      .flat_map(|(route, list)| list.iter().map(move |series| (Some(&**route), series)));
    routes.chain(self.unmatched.iter().map(|series| (None, series)))
  }

  fn add(&mut self, other: &Self) {
    for (route, series) in other.iter() {
      let bounds = series.buckets.len() - 1;
      self.update(route, &series.method, series.status, bounds, |sum| {
        sum.micros += series.micros;
        for (sum, count) in sum.buckets.iter_mut().zip(&series.buckets) {
          *sum += count;
        }
      });
    }
  }
}

impl Collector for Requests {
  fn desc(&self) -> Vec<&Desc> {
    vec![&self.0.total, &self.0.by_route, &self.0.duration]
  }

  fn collect(&self) -> Vec<proto::MetricFamily> {
    let mut sum = Counts::default();
    for counts in &self.0.threads {
      sum.add(&counts.lock());
    }
    let (mut total, mut by_route, mut duration) = (Vec::new(), Vec::new(), Vec::new());
    for (route, series) in sum.iter() {
      let labels = [&*series.method, route_label(route), series.status.as_str()];
      let labels = (LABELS.iter().zip(labels)).map(|(name, value)| {
        let mut pair = proto::LabelPair::default();
        pair.set_name((*name).into());
        pair.set_value(value.into());
        pair
      });
      let metric = proto::Metric::from_label(labels.collect());

      let histogram = self.0.histogram(series);
      let mut counter = proto::Counter::default();
      counter.set_value(histogram.get_sample_count() as f64);
      let mut count = metric.clone();
      count.set_counter(counter);
      if route.is_some() {
        by_route.push(count.clone());
      }
      total.push(count);

      let mut latency = metric;
      latency.set_histogram(histogram);
      duration.push(latency);
    }
    vec![
      family(&self.0.total, proto::MetricType::COUNTER, total),
      family(&self.0.by_route, proto::MetricType::COUNTER, by_route),
      family(&self.0.duration, proto::MetricType::HISTOGRAM, duration),
    ]
  }
}

impl Inner {
  fn histogram(&self, series: &Series) -> proto::Histogram {
    let mut count = 0;
    let buckets = self.bounds.iter().zip(&series.buckets).map(|(bound, n)| {
      count += n;
      let mut bucket = proto::Bucket::default();
      bucket.set_upper_bound(*bound);
      bucket.set_cumulative_count(count);
      bucket
    });
    let mut histogram = proto::Histogram::default();
    histogram.set_bucket(buckets.collect());
    histogram.set_sample_count(series.buckets.iter().sum());
    histogram.set_sample_sum(seconds(series.micros));
    histogram
  }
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
