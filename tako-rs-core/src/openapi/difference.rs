use std::collections::BTreeSet;
use std::fmt;

use http::Method;

use super::parameters;
use super::template;
use crate::router::Mode;
use crate::router::Router;

/// Something that a document says about a router and that is not so, or the other way round.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Difference {
  /// A route that the document leaves out. [`Route::hidden`](crate::route::Route::hidden) says
  /// that it is meant to.
  Undocumented { method: Method, path: String },
  /// An operation that no route serves.
  NoRoute { method: Method, path: String },
  /// An operation that does not describe a parameter of its path, which makes it invalid.
  MissingParameter {
    method: Method,
    path: String,
    name: String,
  },
  /// An operation that describes a path parameter which its path does not have.
  UnknownParameter {
    method: Method,
    path: String,
    name: String,
  },
}

impl fmt::Display for Difference {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Undocumented { method, path } => write!(f, "{method} {path} is not documented"),
      Self::NoRoute { method, path } => write!(f, "{method} {path} has no route"),
      Self::MissingParameter { method, path, name } => {
        write!(
          f,
          "{method} {path} does not describe its parameter `{name}`"
        )
      }
      Self::UnknownParameter { method, path, name } => {
        write!(f, "{method} {path} has no parameter `{name}`")
      }
    }
  }
}

/// An operation as a document has it.
pub(super) struct Described {
  pub(super) method: Method,
  pub(super) path: String,
  /// The names of its path parameters.
  pub(super) parameters: Vec<String>,
}

pub(super) fn differences<M: Mode>(
  router: &Router<M>,
  operations: Vec<Described>,
) -> Vec<Difference> {
  let key = |method: &Method, path: &str| (method.as_str().to_owned(), path.to_owned());
  let documented = (operations.iter())
    .map(|operation| key(&operation.method, &operation.path))
    .collect::<BTreeSet<_>>();
  let mut found = Vec::new();
  let mut served = BTreeSet::new();
  for route in router.routes() {
    let (method, path) = (&route.method, template(&route.path));
    let new = served.insert(key(method, &path));
    let hidden = (route.openapi_metadata()).is_some_and(|metadata| metadata.hidden);
    if new && !hidden && has_operation(method) && !documented.contains(&key(method, &path)) {
      found.push(Difference::Undocumented {
        method: method.clone(),
        path,
      });
    }
  }
  for operation in operations {
    let Described {
      method,
      path,
      parameters: described,
    } = operation;
    // A `GET` route answers `HEAD` too.
    let by_get = method == Method::HEAD && served.contains(&key(&Method::GET, &path));
    if !by_get && !served.contains(&key(&method, &path)) {
      found.push(Difference::NoRoute {
        method: method.clone(),
        path: path.clone(),
      });
    }
    let names = parameters(&path);
    let missing = (names.iter()).filter(|name| !described.iter().any(|known| known == *name));
    found.extend(missing.map(|name| Difference::MissingParameter {
      method: method.clone(),
      path: path.clone(),
      name: (*name).to_owned(),
    }));
    let unknown = (described.iter()).filter(|name| !names.contains(&name.as_str()));
    found.extend(unknown.map(|name| Difference::UnknownParameter {
      method: method.clone(),
      path: path.clone(),
      name: name.clone(),
    }));
  }
  found
}

/// Whether a document has a place for `method`.
fn has_operation(method: &Method) -> bool {
  matches!(
    method.as_str(),
    "GET" | "PUT" | "POST" | "DELETE" | "OPTIONS" | "HEAD" | "PATCH" | "TRACE"
  )
}
