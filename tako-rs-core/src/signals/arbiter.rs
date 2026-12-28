use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use arc_swap::ArcSwap;
use futures_util::future::join_all;
use tokio::sync::broadcast;

use super::event::Event;
use super::event::Heard;
use super::signal::RpcHandler;
use super::signal::Signal;
use super::signal::SignalExporter;
use super::signal::SignalHandler;
use crate::types::BuildHasher;

#[cfg(test)]
mod lifetime_tests;
#[cfg(test)]
mod merge_tests;

const DEFAULT_BROADCAST_CAPACITY: usize = 64;
static GLOBAL_BROADCAST_CAPACITY: AtomicUsize = AtomicUsize::new(DEFAULT_BROADCAST_CAPACITY);
static EXPORTER_KEY_COUNTER: AtomicU64 = AtomicU64::new(0);

type Map<K, V> = scc::HashMap<K, V, BuildHasher>;

#[derive(Default)]
pub(crate) struct Inner {
  handlers: Map<String, Arc<Vec<SignalHandler>>>,
  has_listeners: AtomicBool,
  heard: Heard,
  prefix_topics: ArcSwap<Vec<(String, broadcast::Sender<Signal>)>>,
  topics: Map<String, Vec<broadcast::Sender<Signal>>>,
  pub(crate) rpc: Map<String, RpcHandler>,
  exporters: ArcSwap<Vec<(u64, SignalExporter)>>,
}

/// Dispatches signals to handlers, subscribers and exporters; clones share them.
#[derive(Clone, Default)]
pub struct SignalArbiter {
  pub(crate) inner: Arc<Inner>,
}

static APP_SIGNAL_ARBITER: LazyLock<SignalArbiter> = LazyLock::new(SignalArbiter::new);

/// The process-wide arbiter, which also receives the server, connection and request signals.
pub fn app_signals() -> &'static SignalArbiter {
  &APP_SIGNAL_ARBITER
}

impl SignalArbiter {
  pub fn new() -> Self {
    Self::default()
  }

  /// Whether anything ever listened here, so callers can skip building unused signals.
  pub fn has_listeners(&self) -> bool {
    self.inner.has_listeners.load(Ordering::Acquire)
  }

  /// Whether something ever listened to `event` here.
  pub(crate) fn hears(&self, event: Event) -> bool {
    self.inner.heard.has(event)
  }

  /// Whether something ever listened to a request or route event here.
  pub(crate) fn hears_requests(&self) -> bool {
    self.inner.heard.any_request()
  }

  /// Notes a listener that takes the ids `takes` accepts.
  fn listens(&self, takes: impl Fn(&str) -> bool) {
    self.inner.heard.add(takes);
    self.inner.has_listeners.store(true, Ordering::Release);
  }

  /// Capacity of the topics created afterwards in every arbiter, clamped to
  /// `1..=`[`MAX_BROADCAST_CAPACITY`](super::MAX_BROADCAST_CAPACITY).
  pub fn set_global_broadcast_capacity(capacity: usize) {
    let cap = capacity.clamp(1, super::signal::MAX_BROADCAST_CAPACITY);
    GLOBAL_BROADCAST_CAPACITY.store(cap, Ordering::SeqCst);
  }

  pub fn global_broadcast_capacity() -> usize {
    GLOBAL_BROADCAST_CAPACITY.load(Ordering::SeqCst)
  }

  pub(crate) fn topic_sender(&self, id: &str) -> broadcast::Sender<Signal> {
    if let Some(existing) = self.inner.topics.get_sync(id) {
      existing[0].clone()
    } else {
      let cap = GLOBAL_BROADCAST_CAPACITY.load(Ordering::SeqCst);
      let (tx, _rx) = broadcast::channel(cap);
      let entry = self
        .inner
        .topics
        .entry_sync(id.to_string())
        .or_insert(vec![tx]);
      entry[0].clone()
    }
  }

  /// Registers a handler for `id`; [`emit`](Self::emit) runs an id's handlers concurrently.
  pub fn on<F, Fut>(&self, id: impl Into<String>, handler: F)
  where
    F: Fn(Signal) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
  {
    let id = id.into();
    let handler: SignalHandler = Arc::new(move |signal: Signal| {
      let fut = handler(signal);
      Box::pin(fut)
    });

    {
      let mut handlers = self.inner.handlers.entry_sync(id.clone()).or_default();
      Arc::make_mut(handlers.get_mut()).push(handler);
    }
    self.listens(|known| known == id);
  }

  /// Subscribes to signals with exactly `id`. Each topic lives as long as the arbiter, so keep
  /// ids low-cardinality and put per-request data in the metadata.
  pub fn subscribe(&self, id: impl AsRef<str>) -> broadcast::Receiver<Signal> {
    let id_str = id.as_ref();
    let sender = self.topic_sender(id_str);
    let receiver = sender.subscribe();
    self.listens(|known| known == id_str);
    receiver
  }

  /// Subscribes to every id starting with `prefix`; a trailing `*` is ignored.
  /// Dropped subscriptions are removed on subscription, emission, merge or introspection.
  pub fn subscribe_prefix(&self, prefix: impl AsRef<str>) -> broadcast::Receiver<Signal> {
    let key = prefix.as_ref().trim_end_matches('*').to_string();
    let (sender, receiver) = broadcast::channel(Self::global_broadcast_capacity());
    self.inner.prefix_topics.rcu(|current| {
      let mut next = current
        .iter()
        .filter(|(_, sender)| sender.receiver_count() != 0)
        .cloned()
        .collect::<Vec<_>>();
      next.push((key.clone(), sender.clone()));
      Arc::new(next)
    });
    self.listens(|known| known.starts_with(&key));
    receiver
  }

  pub fn subscribe_all(&self) -> broadcast::Receiver<Signal> {
    self.subscribe_prefix("")
  }

  pub(crate) fn broadcast(&self, signal: &Signal) {
    if let Some(senders) = self.inner.topics.get_sync(signal.id.as_ref()) {
      for sender in senders.iter() {
        let _ = sender.send(signal.clone());
      }
    }

    self.prune_prefix_topics();
    for (prefix, sender) in self.inner.prefix_topics.load().iter() {
      if signal.id.starts_with(prefix.as_str()) {
        let _ = sender.send(signal.clone());
      }
    }
  }

  fn prune_prefix_topics(&self) {
    if self
      .inner
      .prefix_topics
      .load()
      .iter()
      .all(|(_, sender)| sender.receiver_count() != 0)
    {
      return;
    }
    self.inner.prefix_topics.rcu(|current| {
      Arc::new(
        current
          .iter()
          .filter(|(_, sender)| sender.receiver_count() != 0)
          .cloned()
          .collect(),
      )
    });
  }

  /// Waits for the next signal with `id`; `None` once the topic closes.
  pub async fn once(&self, id: impl AsRef<str>) -> Option<Signal> {
    let mut rx = self.subscribe(id);
    loop {
      match rx.recv().await {
        Ok(sig) => return Some(sig),
        Err(broadcast::error::RecvError::Lagged(_)) => {}
        Err(_) => return None,
      }
    }
  }

  /// Sends `signal` to subscribers and exporters, then awaits its handlers, which run
  /// concurrently.
  pub async fn emit(&self, signal: Signal) {
    if !self.has_listeners() {
      return;
    }
    self.broadcast(&signal);
    for (_, exporter) in self.inner.exporters.load().iter() {
      exporter(&signal);
    }

    let handlers = (self.inner.handlers).read_sync(signal.id.as_ref(), |_, list| list.clone());
    match handlers.as_ref().map(|list| list.as_slice()) {
      None | Some([]) => {}
      Some([handler]) => handler(signal).await,
      Some(handlers) => {
        join_all(handlers.iter().map(|handler| handler(signal.clone()))).await;
      }
    }
  }

  /// Emits on [`app_signals`].
  pub async fn emit_app(signal: Signal) {
    app_signals().emit(signal).await;
  }

  /// Registers a callback run for every signal this arbiter emits; router merges keep it.
  pub fn register_exporter<F>(&self, exporter: F)
  where
    F: Fn(&Signal) + Send + Sync + 'static,
  {
    let key = EXPORTER_KEY_COUNTER.fetch_add(1, Ordering::Relaxed);
    let exporter: SignalExporter = Arc::new(exporter);
    self.inner.exporters.rcu(|current| {
      let mut next = (**current).clone();
      next.push((key, exporter.clone()));
      next
    });
    self.listens(|_| true);
  }

  /// Copies `other`'s handlers, subscriptions, RPCs and exporters into `self`; `other` wins
  /// when both register an RPC under one id. Existing subscribers on either arbiter keep
  /// receiving events; copying the same subscription or handler again never duplicates it.
  pub(crate) fn merge_from(&self, other: &SignalArbiter) {
    if Arc::ptr_eq(&self.inner, &other.inner) {
      return;
    }
    other.prune_prefix_topics();
    self.prune_prefix_topics();
    let prefixes = other.inner.prefix_topics.load_full();
    self.inner.prefix_topics.rcu(|current| {
      let mut next = (**current).clone();
      for (prefix, sender) in prefixes.iter() {
        if !next
          .iter()
          .any(|(_, existing)| existing.same_channel(sender))
        {
          next.push((prefix.clone(), sender.clone()));
        }
      }
      Arc::new(next)
    });
    other.inner.handlers.iter_sync(|id, handlers| {
      let mut entry = self.inner.handlers.entry_sync(id.clone()).or_default();
      let merged = Arc::make_mut(entry.get_mut());
      for handler in handlers.iter() {
        if !merged.iter().any(|existing| Arc::ptr_eq(existing, handler)) {
          merged.push(handler.clone());
        }
      }
      true
    });

    other.inner.topics.iter_sync(|k, v| {
      let mut entry = self.inner.topics.entry_sync(k.clone()).or_default();
      for sender in v {
        if !entry.iter().any(|existing| existing.same_channel(sender)) {
          entry.get_mut().push(sender.clone());
        }
      }
      true
    });

    other.inner.rpc.iter_sync(|k, v| {
      self.inner.rpc.upsert_sync(k.clone(), v.clone());
      true
    });

    let exporters = other.inner.exporters.load_full();
    self.inner.exporters.rcu(|current| {
      let mut next = (**current).clone();
      for (key, exporter) in exporters.iter() {
        if !next.iter().any(|(existing, _)| existing == key) {
          next.push((*key, exporter.clone()));
        }
      }
      next
    });
    self.inner.heard.merge(&other.inner.heard);
    if other.has_listeners() {
      self.inner.has_listeners.store(true, Ordering::Release);
    }
  }

  /// Ids of the exact-id topics created so far.
  pub fn signal_ids(&self) -> Vec<String> {
    let mut ids = Vec::new();
    self.inner.topics.iter_sync(|k, _| {
      if !k.ends_with('*') {
        ids.push(k.clone());
      }
      true
    });
    ids
  }

  /// Subscribed prefixes, each with a trailing `*`, sorted and deduplicated.
  pub fn signal_prefixes(&self) -> Vec<String> {
    self.prune_prefix_topics();
    let mut prefixes = self
      .inner
      .prefix_topics
      .load()
      .iter()
      .map(|(prefix, _)| format!("{prefix}*"))
      .collect::<Vec<_>>();
    prefixes.sort();
    prefixes.dedup();
    prefixes
  }
}
