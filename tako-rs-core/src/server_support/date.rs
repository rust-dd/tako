use std::cell::RefCell;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use http::HeaderValue;

thread_local! {
  static CACHED: RefCell<(u64, HeaderValue)> =
    const { RefCell::new((u64::MAX, HeaderValue::from_static(""))) };
}

/// The current time as an HTTP `Date` value, formatted at most once a second per thread.
#[must_use]
pub fn http_date() -> HeaderValue {
  let now = SystemTime::now();
  let second = now
    .duration_since(UNIX_EPOCH)
    .map_or(0, |since| since.as_secs());
  CACHED.with(|cached| {
    let mut cached = cached.borrow_mut();
    if cached.0 != second {
      let formatted = httpdate::fmt_http_date(now);
      cached.1 = HeaderValue::from_str(&formatted).unwrap_or(HeaderValue::from_static(""));
      cached.0 = second;
    }
    cached.1.clone()
  })
}
