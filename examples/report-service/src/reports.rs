use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use tokio::sync::watch;

use crate::messages::Report;

/// The reports by id, each with those who watch it; a database in a real service.
#[derive(Clone, Default)]
pub struct Reports(Arc<Mutex<HashMap<String, watch::Sender<Report>>>>);

impl Reports {
  fn lock(&self) -> MutexGuard<'_, HashMap<String, watch::Sender<Report>>> {
    self.0.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// Adds the report, or returns the one that has its id already.
  pub fn add(&self, report: Report) -> Result<(), Report> {
    match self.lock().entry(report.id.clone()) {
      Entry::Occupied(known) => Err(known.get().borrow().clone()),
      Entry::Vacant(free) => {
        free.insert(watch::Sender::new(report));
        Ok(())
      }
    }
  }

  pub fn remove(&self, id: &str) {
    self.lock().remove(id);
  }

  pub fn watch(&self, id: &str) -> Option<watch::Receiver<Report>> {
    self.lock().get(id).map(watch::Sender::subscribe)
  }

  /// Changes the report and tells those who watch it.
  pub fn change(&self, id: &str, change: impl FnOnce(&mut Report)) {
    if let Some(report) = self.lock().get(id) {
      report.send_modify(change);
    }
  }
}
