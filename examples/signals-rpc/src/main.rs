use std::collections::HashMap;
use std::sync::Arc;

use tako::signals::Signal;
use tako::signals::SignalArbiter;
use tako::types::BuildHasher;

struct AddRequest {
  a: i32,
  b: i32,
}

#[derive(Clone)]
struct AddResponse {
  sum: i32,
}

#[tokio::main]
async fn main() {
  let arbiter = SignalArbiter::new();

  arbiter.register_rpc("rpc.add", |req: Arc<AddRequest>| async move {
    AddResponse { sum: req.a + req.b }
  });
  if let Some(res) = arbiter
    .call_rpc::<AddRequest, AddResponse>("rpc.add", AddRequest { a: 2, b: 40 })
    .await
  {
    println!("[signals-rpc] 2 + 40 = {}", res.sum);
  }

  let mut meta = HashMap::<_, _, BuildHasher>::default();
  meta.insert("message".to_string(), "hello from signals-rpc".to_string());

  // `once` listens from its first poll on, so it has to be polled before the signal is sent.
  let (received, ()) = tokio::join!(
    biased;
    arbiter.once("custom.event"),
    arbiter.emit(Signal::with_metadata("custom.event", meta)),
  );
  if let Some(signal) = received {
    println!("[signals-rpc] received custom.event: {:?}", signal.metadata);
  }
}
