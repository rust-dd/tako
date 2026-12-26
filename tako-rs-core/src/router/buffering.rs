//! What a router sets for the request bodies and messages its handlers buffer.

use std::sync::Arc;

use http::Extensions;
use thread_local::ThreadLocal;

use crate::budget::MemoryBudget;
use crate::extractors::body::BodyLimit;
use crate::extractors::body::BodyPace;

#[derive(Clone, Default)]
pub(crate) struct Buffering {
  pub(crate) limit: Option<BodyLimit>,
  pub(crate) pace: Option<BodyPace>,
  budget: Option<Arc<RouterBudget>>,
}

struct RouterBudget {
  budget: MemoryBudget,
  /// Handles that forward to `budget`, so requests clone no count shared between workers.
  handles: ThreadLocal<MemoryBudget>,
}

impl Buffering {
  pub(crate) fn set_budget(&mut self, budget: MemoryBudget) {
    self.budget = Some(Arc::new(RouterBudget {
      budget,
      handles: ThreadLocal::new(),
    }));
  }

  /// These settings, with those of `outer` where one is not set.
  pub(crate) fn within(&self, outer: &Self) -> Self {
    Self {
      limit: self.limit.or(outer.limit),
      pace: self.pace.or(outer.pace),
      budget: self.budget.as_ref().or(outer.budget.as_ref()).cloned(),
    }
  }

  /// Attaches the budget and pace of `route`, or of its router, and counts them.
  #[inline]
  pub(crate) fn attach(&self, route: Option<&Self>, extensions: &mut Extensions) -> usize {
    if self.is_default() && route.is_none_or(Self::is_default) {
      return 0;
    }
    self.attach_set(route, extensions)
  }

  #[inline]
  fn is_default(&self) -> bool {
    self.budget.is_none() && self.pace.is_none()
  }

  #[inline(never)]
  fn attach_set(&self, route: Option<&Self>, extensions: &mut Extensions) -> usize {
    let mut count = 0;
    if let Some(shared) = (route.and_then(|route| route.budget.as_ref())).or(self.budget.as_ref()) {
      let handle = (shared.handles).get_or(|| MemoryBudget::new(shared.budget.clone()));
      extensions.insert(handle.clone());
      count += 1;
    }
    if let Some(pace) = route.and_then(|route| route.pace).or(self.pace) {
      extensions.insert(pace);
      count += 1;
    }
    count
  }
}
