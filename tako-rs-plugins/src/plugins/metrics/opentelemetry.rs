mod jobs;

use anyhow::Result;
use tako_rs_core::router::Router;

pub use self::jobs::OtelQueueMetrics;
use crate::plugins::metrics::DEFAULT_LATENCY_BUCKETS_SEC;
use crate::plugins::metrics::MetricsPlugin;

pub mod opentelemetry_backend {
  use std::mem;
  use std::sync::Arc;

  use http::StatusCode;
  use opentelemetry::KeyValue;
  use opentelemetry::metrics::Counter;
  use opentelemetry::metrics::Histogram;
  use opentelemetry::metrics::Meter;
  use tako_rs_core::Method;
  use tako_rs_core::budget::MemoryPool;
  use tako_rs_core::router::Completed;
  use tako_rs_core::router::EndedStream;
  use tako_rs_core::signals::Signal;

  use super::super::counts::Counts;
  use super::super::counts::Series;
  use super::super::jobs::DEFAULT_JOB_BUCKETS_SEC;
  use super::super::recorder::method_label;
  use super::super::recorder::outcome_label;
  use super::super::recorder::route_label;
  use super::super::recorder::status_label;
  use super::super::recorder::transport_label;
  use crate::plugins::metrics::DEFAULT_LATENCY_BUCKETS_SEC;
  use crate::plugins::metrics::MetricsBackend;

  /// How many latencies a thread keeps of a series before it hands them to the SDK, whose
  /// histogram takes a lock that all threads share.
  const BATCH: usize = 256;

  pub struct OtelMetricsBackend {
    requests: Arc<Counts<Latencies>>,
    duration: Histogram<f64>,
    streams: Histogram<f64>,
    connections_opened_total: Counter<u64>,
    connections_closed_total: Counter<u64>,
  }

  impl OtelMetricsBackend {
    /// Builds the backend with the default latency buckets.
    pub fn new(meter: Meter) -> Self {
      Self::with_buckets(meter, DEFAULT_LATENCY_BUCKETS_SEC.to_vec())
    }

    /// Takes the upper bounds of the latency buckets in seconds, in ascending order.
    pub fn with_buckets(meter: Meter, buckets: Vec<f64>) -> Self {
      let duration = (meter.f64_histogram("tako_http_request_duration_seconds"))
        .with_unit("s")
        .with_boundaries(buckets)
        .build();
      let requests = Arc::new(Counts::<Latencies>::default());
      flush_on_export(&meter, Arc::clone(&requests), duration.clone());
      let active = Arc::clone(&requests);
      meter
        .i64_observable_gauge("tako_http_requests_in_progress")
        .with_callback(move |gauge| gauge.observe(active.active(), &[]))
        .build();
      let streaming = Arc::clone(&requests);
      meter
        .i64_observable_gauge("tako_http_response_streams_in_progress")
        .with_callback(move |gauge| gauge.observe(streaming.streams(), &[]))
        .build();
      export_budget(&meter);
      let streams = (meter.f64_histogram("tako_http_response_stream_duration_seconds"))
        .with_unit("s")
        .with_boundaries(DEFAULT_JOB_BUCKETS_SEC.to_vec())
        .build();
      let connections_opened_total = meter.u64_counter("tako_connections_opened_total").build();
      let connections_closed_total = meter.u64_counter("tako_connections_closed_total").build();

      Self {
        requests,
        duration,
        streams,
        connections_opened_total,
        connections_closed_total,
      }
    }
  }

  #[derive(Default)]
  struct Latencies {
    count: u64,
    /// Of response bodies, and not yet counted either.
    bytes: u64,
    /// In seconds, and not yet in the histogram.
    pending: Vec<f64>,
  }

  fn labels(route: Option<&str>, method: &str, status: Option<StatusCode>) -> [KeyValue; 3] {
    [
      KeyValue::new("method", method.to_owned()),
      KeyValue::new("route", route_label(route).to_owned()),
      KeyValue::new("status", status_label(status)),
    ]
  }

  /// Hands the SDK's instruments what the threads counted, just before each export reads them.
  fn flush_on_export(meter: &Meter, requests: Arc<Counts<Latencies>>, duration: Histogram<f64>) {
    let total = meter.u64_counter("tako_http_requests_total").build();
    let by_route = meter.u64_counter("tako_route_requests_total").build();
    let bytes = (meter.u64_counter("tako_http_response_body_bytes_total"))
      .with_unit("By")
      .build();
    let flush = move || {
      requests.for_each_thread(|thread| {
        for (route, series) in thread.iter_mut() {
          let Series {
            method,
            status,
            value,
          } = series;
          let (count, sent) = (mem::take(&mut value.count), mem::take(&mut value.bytes));
          if count == 0 && sent == 0 {
            continue;
          }
          let labels = labels(route, method, *status);
          bytes.add(sent, &labels);
          for seconds in value.pending.drain(..) {
            duration.record(seconds, &labels);
          }
          total.add(count, &labels);
          if route.is_some() {
            by_route.add(count, &labels);
          }
        }
      });
    };
    // It observes nothing, so it is never exported: only its callback is of use.
    meter
      .u64_observable_counter("tako_requests_flush")
      .with_callback(move |_| flush())
      .build();
  }

  /// Reads [`MemoryPool::process`] on each export.
  fn export_budget(meter: &Meter) {
    (meter.u64_observable_gauge("tako_memory_budget_held_bytes"))
      .with_unit("By")
      .with_callback(|gauge| gauge.observe(MemoryPool::process().held() as u64, &[]))
      .build();
    (meter.u64_observable_gauge("tako_memory_budget_limit_bytes"))
      .with_unit("By")
      .with_callback(|gauge| gauge.observe(MemoryPool::process().limit() as u64, &[]))
      .build();
    (meter.u64_observable_counter("tako_memory_budget_refusals_total"))
      .with_callback(|counter| counter.observe(MemoryPool::process().refused(), &[]))
      .build();
  }

  impl MetricsBackend for OtelMetricsBackend {
    fn on_request_started(&self, _method: &Method, _route: Option<&str>) {
      self.requests.start();
    }

    fn on_request_completed(&self, request: &Completed<'_>) {
      let status = request.outcome.status();
      self.requests.record(request, Latencies::default, |series| {
        series.count += 1;
        series.bytes += request.body.unwrap_or(0);
        series.pending.push(request.elapsed.as_secs_f64());
        if series.pending.len() == BATCH {
          let labels = labels(
            request.route,
            method_label(request.method, request.route),
            status,
          );
          for seconds in series.pending.drain(..) {
            self.duration.record(seconds, &labels);
          }
        }
      });
    }

    fn on_stream_ended(&self, stream: &EndedStream<'_>) {
      (self.requests).record_stream(stream, Latencies::default, |series| {
        series.bytes += stream.end.bytes;
      });
      let labels = [
        KeyValue::new(
          "method",
          method_label(stream.method, stream.route).to_owned(),
        ),
        KeyValue::new("route", route_label(stream.route).to_owned()),
        KeyValue::new("outcome", outcome_label(stream.end.outcome)),
      ];
      self.streams.record(stream.elapsed.as_secs_f64(), &labels);
    }

    fn on_connection_opened(&self, signal: &Signal) {
      self
        .connections_opened_total
        .add(1, &[KeyValue::new("transport", transport_label(signal))]);
    }

    fn on_connection_closed(&self, signal: &Signal) {
      self
        .connections_closed_total
        .add(1, &[KeyValue::new("transport", transport_label(signal))]);
    }
  }
}

#[derive(Clone)]
pub struct OtelMetricsConfig {
  /// Default: `tako`.
  pub meter_name: &'static str,
  /// OTLP/HTTP metrics endpoint; default `http://localhost:4318/v1/metrics`.
  pub endpoint: String,
  /// Latency histogram bucket boundaries (seconds). Defaults to
  /// [`DEFAULT_LATENCY_BUCKETS_SEC`].
  pub buckets: Vec<f64>,
}

impl Default for OtelMetricsConfig {
  fn default() -> Self {
    Self {
      meter_name: "tako",
      endpoint: "http://localhost:4318/v1/metrics".to_string(),
      buckets: DEFAULT_LATENCY_BUCKETS_SEC.to_vec(),
    }
  }
}

impl OtelMetricsConfig {
  pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
    self.endpoint = endpoint.into();
    self
  }

  pub fn with_meter_name(mut self, name: &'static str) -> Self {
    self.meter_name = name;
    self
  }

  pub fn with_buckets(mut self, buckets: Vec<f64>) -> Self {
    self.buckets = buckets;
    self
  }

  /// Also sets the global meter provider. Keep the returned provider alive and call its
  /// `shutdown()` during graceful shutdown.
  pub fn install(
    self,
    router: &mut Router,
  ) -> Result<opentelemetry_sdk::metrics::SdkMeterProvider> {
    use opentelemetry::global;
    use opentelemetry_otlp::WithExportConfig;

    let exporter = opentelemetry_otlp::MetricExporter::builder()
      .with_http()
      .with_endpoint(&self.endpoint)
      .build()
      .map_err(|e| anyhow::anyhow!("failed to create OTLP metric exporter: {e}"))?;

    let meter_provider = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
      .with_periodic_exporter(exporter)
      .build();

    global::set_meter_provider(meter_provider.clone());

    let meter = global::meter(self.meter_name);
    let backend = opentelemetry_backend::OtelMetricsBackend::with_buckets(meter, self.buckets);
    let plugin = MetricsPlugin::new(backend);

    router.plugin(plugin);

    Ok(meter_provider)
  }
}
