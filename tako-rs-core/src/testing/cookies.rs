use std::time::SystemTime;

struct Cookie {
  name: String,
  value: String,
  path: String,
}

/// The cookies of one client; they are sent whatever their `Domain` and `Secure` say.
#[derive(Default)]
pub(super) struct Jar(Vec<Cookie>);

impl Jar {
  pub(super) fn get(&self, name: &str) -> Option<String> {
    let cookie = self.0.iter().find(|cookie| cookie.name == name)?;
    Some(cookie.value.clone())
  }

  pub(super) fn set(&mut self, name: &str, value: &str, path: &str) {
    self.remove(name, path);
    self.0.push(Cookie {
      name: name.to_owned(),
      value: value.to_owned(),
      path: path.to_owned(),
    });
  }

  fn remove(&mut self, name: &str, path: &str) {
    self
      .0
      .retain(|cookie| cookie.name != name || cookie.path != path);
  }

  /// Applies a `Set-Cookie` line of a response to a request for `path`.
  pub(super) fn store(&mut self, line: &str, path: &str) {
    let mut parts = line.split(';').map(str::trim);
    let Some((name, value)) = parts.next().and_then(|pair| pair.split_once('=')) else {
      return;
    };
    let mut scope = None;
    let mut expired = None;
    let mut aged = None;
    for part in parts {
      let (key, text) = part.split_once('=').unwrap_or((part, ""));
      if key.eq_ignore_ascii_case("path") {
        scope = text.starts_with('/').then_some(text);
      } else if key.eq_ignore_ascii_case("max-age") {
        aged = text.parse::<i64>().ok().map(|seconds| seconds <= 0);
      } else if key.eq_ignore_ascii_case("expires") {
        let at = httpdate::parse_http_date(text).ok();
        expired = at.map(|at| at <= SystemTime::now());
      }
    }
    let scope = scope.unwrap_or_else(|| default_path(path));
    if aged.or(expired).unwrap_or(false) {
      self.remove(name, scope);
    } else {
      self.set(name, value, scope);
    }
  }

  /// The `Cookie` line for a request for `path`, with the most specific paths first.
  pub(super) fn line(&self, path: &str) -> Option<String> {
    let mut sent = (self.0.iter())
      .filter(|cookie| covers(&cookie.path, path))
      .collect::<Vec<_>>();
    sent.sort_by_key(|cookie| std::cmp::Reverse(cookie.path.len()));
    let pairs = sent
      .iter()
      .map(|cookie| format!("{}={}", cookie.name, cookie.value))
      .collect::<Vec<_>>();
    (!pairs.is_empty()).then(|| pairs.join("; "))
  }
}

/// RFC 6265, 5.1.4: the directory of the request's path.
fn default_path(path: &str) -> &str {
  match path.rfind('/') {
    None | Some(0) => "/",
    Some(end) => &path[..end],
  }
}

fn covers(scope: &str, path: &str) -> bool {
  path
    .strip_prefix(scope)
    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || scope.ends_with('/'))
}
