use std::env;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use tako::Backend;
use tako::Method;
use tako::Server;
use tako::responder::Responder;
use tako::router::Router;
use tako::server::Http1;

static GLOBAL_HITS: AtomicU64 = AtomicU64::new(0);

async fn hello() -> impl Responder {
  GLOBAL_HITS.fetch_add(1, Ordering::Relaxed);
  "Hello, World!"
}

fn build_router() -> Router {
  let mut router = Router::new();
  router.route(Method::GET, "/", hello);
  router
}

fn spawn_reporter() {
  std::thread::spawn(|| {
    let mut last = 0u64;
    loop {
      std::thread::sleep(std::time::Duration::from_secs(5));
      let total = GLOBAL_HITS.load(Ordering::Relaxed);
      let delta = total - last;
      last = total;
      eprintln!("[reporter] +{delta} req/5s, total={total}");
    }
  });
}

fn main() {
  let mode = env::args().nth(1).unwrap_or_else(|| "multi".to_string());
  let addr = env::args()
    .nth(2)
    .unwrap_or_else(|| "127.0.0.1:8080".to_string());
  let workers: usize = env::args()
    .nth(3)
    .and_then(|s| s.parse().ok())
    .unwrap_or_else(|| {
      std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
    });

  eprintln!("bench-pt mode={mode} addr={addr} workers={workers}");
  spawn_reporter();

  let server = Server::builder();
  let router = build_router();
  let served = match mode.as_str() {
    "multi" => server
      .multi_threaded(Backend::Tokio)
      .worker_threads(workers)
      .listen(Http1, addr.as_str())
      .serve(router),
    "pt-tokio" => server
      .thread_per_core(Backend::Tokio)
      .workers(workers)
      .listen(Http1, addr.as_str())
      .serve(router),
    "pt-compio" => server
      .thread_per_core(Backend::Compio)
      .workers(workers)
      .listen(Http1, addr.as_str())
      .serve(router),
    _ => {
      eprintln!("unsupported mode {mode:?}: multi | pt-tokio | pt-compio");
      std::process::exit(2);
    }
  };
  served.expect("HTTP server failed");
}
