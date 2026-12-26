//! Field names as `http` has them, known ones without parsing or allocating.

use http::HeaderName;
use tako_rs_proto::names;
use tako_rs_proto::names::Name;

/// [`names::KNOWN`]; clones share its static memory.
static KNOWN: [HeaderName; names::KNOWN.len()] = {
  let mut known = [const { HeaderName::from_static("te") }; names::KNOWN.len()];
  let mut id = 0;
  while id < known.len() {
    let name = HeaderName::from_static(names::KNOWN[id]);
    // Assigning would drop the name replaced, which a static cannot do.
    std::mem::forget(std::mem::replace(&mut known[id], name));
    id += 1;
  }
  known
};

/// `None` when `name` is not a valid field name.
#[inline]
pub(super) fn header(name: Name<'_>) -> Option<HeaderName> {
  match name {
    Name::Known(id) => Some(KNOWN[id].clone()),
    Name::Other(name) => HeaderName::from_bytes(name).ok(),
  }
}
