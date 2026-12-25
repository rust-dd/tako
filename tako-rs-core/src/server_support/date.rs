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
  cached(HeaderValue::clone)
}

/// [`http_date`]'s bytes, copied out so no reference count is taken.
pub(crate) fn http_date_bytes() -> [u8; 29] {
  // An IMF-fixdate is always 29 bytes long.
  cached(|value| {
    value
      .as_bytes()
      .try_into()
      .unwrap_or(*b"Thu, 01 Jan 1970 00:00:00 GMT")
  })
}

fn cached<T>(read: impl FnOnce(&HeaderValue) -> T) -> T {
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
    read(&cached.1)
  })
}
