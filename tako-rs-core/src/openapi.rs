//! `OpenAPI` route metadata plus two spec backends: `utoipa` (derive macros, recommended) and
//! `vespera` (a spec built at runtime, also from the routes' metadata).
//!
//! # Examples
//!
//! ```rust,no_run
//! use tako::openapi::utoipa::{OpenApiJson, routes};
//! use tako::router::Router;
//!
//! #[utoipa::path(get, path = "/users/{id}", params(("id" = u64, Path)), responses((status = 200)))]
//! async fn user() -> &'static str {
//!   "user"
//! }
//!
//! let mut router = Router::new();
//! let api = routes!(&mut router, user);
//! router.get("/openapi.json", move || { let api = api.clone(); async move { OpenApiJson(api) } });
//! ```
//!
//! ```rust,no_run
//! use tako::openapi::{OpenApiParameter, ParameterLocation};
//! use tako::openapi::vespera::{Info, generate_openapi_from_routes};
//! use tako::router::Router;
//!
//! let mut router = Router::new();
//! router
//!     .get("/users", async || "users")
//!     .operation_id("listUsers")
//!     .summary("List users")
//!     .tag("users")
//!     .parameter(OpenApiParameter::new("limit", ParameterLocation::Query))
//!     .response(200, "The users")
//!     .security("bearerAuth");
//! let spec = generate_openapi_from_routes(&router, Info::default());
//! ```

use std::collections::BTreeMap;

/// `OpenAPI` operation metadata of one route.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct RouteOpenApi {
  pub operation_id: Option<String>,
  pub summary: Option<String>,
  pub description: Option<String>,
  pub tags: Vec<String>,
  pub deprecated: bool,
  /// Response description per status code.
  pub responses: BTreeMap<u16, String>,
  pub parameters: Vec<OpenApiParameter>,
  pub request_body: Option<OpenApiRequestBody>,
  /// Names of the security schemes the operation requires.
  pub security: Vec<String>,
  /// Leaves the route out of documents.
  pub hidden: bool,
}

#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct OpenApiParameter {
  pub name: String,
  pub location: ParameterLocation,
  pub description: Option<String>,
  pub required: bool,
}

impl OpenApiParameter {
  /// Required only if it is a path parameter, which must be.
  #[must_use]
  pub fn new(name: impl Into<String>, location: ParameterLocation) -> Self {
    Self {
      name: name.into(),
      required: matches!(location, ParameterLocation::Path),
      location,
      description: None,
    }
  }

  #[must_use]
  pub fn description(mut self, text: impl Into<String>) -> Self {
    self.description = Some(text.into());
    self
  }

  #[must_use]
  pub fn required(mut self, required: bool) -> Self {
    self.required = required;
    self
  }
}

#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub enum ParameterLocation {
  #[default]
  Query,
  Header,
  Path,
  Cookie,
}

#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct OpenApiRequestBody {
  pub description: Option<String>,
  pub required: bool,
  /// Media type such as `application/json`.
  pub content_type: String,
  /// Top-level properties of the body's object schema.
  pub schema_properties: Vec<RequestBodyProperty>,
}

impl OpenApiRequestBody {
  /// An optional body, until [`required`](Self::required) says otherwise.
  #[must_use]
  pub fn new(content_type: impl Into<String>) -> Self {
    Self {
      content_type: content_type.into(),
      ..Self::default()
    }
  }

  #[must_use]
  pub fn description(mut self, text: impl Into<String>) -> Self {
    self.description = Some(text.into());
    self
  }

  #[must_use]
  pub fn required(mut self, required: bool) -> Self {
    self.required = required;
    self
  }

  #[must_use]
  pub fn property(mut self, property: RequestBodyProperty) -> Self {
    self.schema_properties.push(property);
    self
  }
}

/// The JSON Schema type of a [`RequestBodyProperty`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum PropertyType {
  #[default]
  String,
  Integer,
  Number,
  Boolean,
  Array,
  Object,
}

#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct RequestBodyProperty {
  pub name: String,
  pub property_type: PropertyType,
  pub description: Option<String>,
}

impl RequestBodyProperty {
  #[must_use]
  pub fn new(name: impl Into<String>, property_type: PropertyType) -> Self {
    Self {
      name: name.into(),
      property_type,
      description: None,
    }
  }

  #[must_use]
  pub fn description(mut self, text: impl Into<String>) -> Self {
    self.description = Some(text.into());
    self
  }
}

/// The path of a route as a document writes it, without the `*` of a catch-all.
fn template(path: &str) -> String {
  path.replace("{*", "{")
}

/// The names of the parameters in a [`template`]. Doubled braces stand for themselves.
fn parameters(template: &str) -> Vec<&str> {
  let mut names = Vec::new();
  let mut rest = template;
  while let Some(start) = rest.find('{') {
    rest = &rest[start + 1..];
    if let Some(literal) = rest.strip_prefix('{') {
      rest = literal;
    } else if let Some(end) = rest.find('}') {
      names.push(&rest[..end]);
      rest = &rest[end + 1..];
    }
  }
  names
}

mod difference;

pub use difference::Difference;

#[cfg(feature = "utoipa")]
#[cfg_attr(docsrs, doc(cfg(feature = "utoipa")))]
pub mod utoipa;

#[cfg(feature = "vespera")]
#[cfg_attr(docsrs, doc(cfg(feature = "vespera")))]
pub mod vespera;

pub mod ui;
