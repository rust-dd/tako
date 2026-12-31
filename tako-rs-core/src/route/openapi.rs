//! `OpenAPI` metadata builders on [`Route`].

use super::Route;
use crate::openapi::RouteOpenApi;

impl<M: crate::router::Mode> Route<M> {
  fn document(&self, set: impl FnOnce(&mut RouteOpenApi)) -> &Self {
    set(self.openapi.write().get_or_insert_default());
    self
  }

  /// Sets a unique operation ID for this route in `OpenAPI` documentation.
  #[cfg_attr(docsrs, doc(cfg(any(feature = "utoipa", feature = "vespera"))))]
  pub fn operation_id(&self, id: impl Into<String>) -> &Self {
    self.document(|openapi| openapi.operation_id = Some(id.into()))
  }

  /// Sets a short summary for this route in `OpenAPI` documentation.
  #[cfg_attr(docsrs, doc(cfg(any(feature = "utoipa", feature = "vespera"))))]
  pub fn summary(&self, summary: impl Into<String>) -> &Self {
    self.document(|openapi| openapi.summary = Some(summary.into()))
  }

  /// Sets a detailed description for this route in `OpenAPI` documentation.
  #[cfg_attr(docsrs, doc(cfg(any(feature = "utoipa", feature = "vespera"))))]
  pub fn description(&self, description: impl Into<String>) -> &Self {
    self.document(|openapi| openapi.description = Some(description.into()))
  }

  /// Adds a tag to group this route in `OpenAPI` documentation.
  #[cfg_attr(docsrs, doc(cfg(any(feature = "utoipa", feature = "vespera"))))]
  pub fn tag(&self, tag: impl Into<String>) -> &Self {
    self.document(|openapi| openapi.tags.push(tag.into()))
  }

  /// Marks this route as deprecated in `OpenAPI` documentation.
  #[cfg_attr(docsrs, doc(cfg(any(feature = "utoipa", feature = "vespera"))))]
  pub fn deprecated(&self) -> &Self {
    self.document(|openapi| openapi.deprecated = true)
  }

  /// Adds a response description for a status code in `OpenAPI` documentation.
  #[cfg_attr(docsrs, doc(cfg(any(feature = "utoipa", feature = "vespera"))))]
  pub fn response(&self, status: u16, description: impl Into<String>) -> &Self {
    self.document(|openapi| {
      openapi.responses.insert(status, description.into());
    })
  }

  /// Adds a parameter definition for this route in `OpenAPI` documentation.
  #[cfg_attr(docsrs, doc(cfg(any(feature = "utoipa", feature = "vespera"))))]
  pub fn parameter(&self, param: crate::openapi::OpenApiParameter) -> &Self {
    self.document(|openapi| openapi.parameters.push(param))
  }

  /// Sets the request body description for this route in `OpenAPI` documentation.
  #[cfg_attr(docsrs, doc(cfg(any(feature = "utoipa", feature = "vespera"))))]
  pub fn request_body(&self, body: crate::openapi::OpenApiRequestBody) -> &Self {
    self.document(|openapi| openapi.request_body = Some(body))
  }

  /// Adds a security requirement for this route in `OpenAPI` documentation.
  #[cfg_attr(docsrs, doc(cfg(any(feature = "utoipa", feature = "vespera"))))]
  pub fn security(&self, requirement: impl Into<String>) -> &Self {
    self.document(|openapi| openapi.security.push(requirement.into()))
  }

  /// Leaves this route out of `OpenAPI` documents, and out of the
  /// [`differences`](crate::openapi::Difference) between them and the router.
  #[cfg_attr(docsrs, doc(cfg(any(feature = "utoipa", feature = "vespera"))))]
  pub fn hidden(&self) -> &Self {
    self.document(|openapi| openapi.hidden = true)
  }

  /// Returns a clone of the `OpenAPI` metadata for this route, if any.
  #[cfg_attr(docsrs, doc(cfg(any(feature = "utoipa", feature = "vespera"))))]
  pub fn openapi_metadata(&self) -> Option<RouteOpenApi> {
    self.openapi.read().clone()
  }
}
