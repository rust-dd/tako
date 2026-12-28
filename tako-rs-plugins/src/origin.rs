//! Origins in the form in which browsers send them.

use url::Url;

/// The origin of `url`, from an `Origin` or a `Referer` header.
pub(crate) fn of(url: &str) -> Option<String> {
  origin(&Url::parse(url).ok()?)
}

/// The origin that a setting names; `None` if it names more than that, or nothing.
pub(crate) fn named(setting: &str) -> Option<String> {
  let url = Url::parse(setting).ok()?;
  let bare = matches!(url.path(), "" | "/") && url.query().is_none() && url.fragment().is_none();
  origin(&url).filter(|_| bare)
}

/// `None` without a host or with credentials; `Url::port` drops default ports.
fn origin(url: &Url) -> Option<String> {
  if !url.username().is_empty() || url.password().is_some() {
    return None;
  }
  let host = url.host_str().filter(|host| !host.is_empty())?;
  let host = host.to_ascii_lowercase();
  let scheme = url.scheme();
  Some(match url.port() {
    Some(port) => format!("{scheme}://{host}:{port}"),
    None => format!("{scheme}://{host}"),
  })
}
