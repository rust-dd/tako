//! `utoipa` integration: derive the spec with `#[derive(OpenApi)]` and serve it with
//! [`OpenApiJson`].

use http::Method;
pub use tako_rs_macros::utoipa_routes as routes;
pub use utoipa::Modify;
pub use utoipa::OpenApi;
pub use utoipa::ToResponse;
pub use utoipa::ToSchema;
pub use utoipa::openapi;
use utoipa::openapi::RefOr;
use utoipa::openapi::path::HttpMethod;
use utoipa::openapi::path::Parameter;
use utoipa::openapi::path::ParameterIn;

use super::Difference;
use super::difference::Described;
use crate::extractors::json::Json;
use crate::handler::RouteHandler;
use crate::responder::Responder;
use crate::router::Mode;
use crate::router::Router;
use crate::router::Shared;
use crate::types::Response;

/// Registers one handler of [`routes!`] and records its operation and schemas in `api`.
#[doc(hidden)]
pub fn __route<P, H, T>(router: &mut Router, api: &mut openapi::OpenApi, handler: H)
where
  P: utoipa::Path + utoipa::__dev::SchemaReferences + for<'t> utoipa::__dev::Tags<'t>,
  H: RouteHandler<T, Shared> + Clone,
{
  let path = P::path();
  let methods = P::methods();
  // The router may add a prefix.
  let mut documented = String::new();
  for method in &methods {
    let route = router.route(http_method(method), &path, handler.clone());
    documented = super::template(&route.path);
  }

  let mut operation = P::operation();
  let tags = P::tags();
  if !tags.is_empty() {
    let operation_tags = operation.tags.get_or_insert_with(Vec::new);
    operation_tags.extend(tags.into_iter().map(str::to_owned));
  }
  api
    .paths
    .add_path_operation(&documented, methods, operation);

  let mut schemas = Vec::new();
  P::schemas(&mut schemas);
  if !schemas.is_empty() {
    let components = api.components.get_or_insert_with(Default::default);
    components.schemas.extend(schemas);
  }
}

fn http_method(method: &HttpMethod) -> Method {
  match method {
    HttpMethod::Get => Method::GET,
    HttpMethod::Post => Method::POST,
    HttpMethod::Put => Method::PUT,
    HttpMethod::Delete => Method::DELETE,
    HttpMethod::Options => Method::OPTIONS,
    HttpMethod::Head => Method::HEAD,
    HttpMethod::Patch => Method::PATCH,
    HttpMethod::Trace => Method::TRACE,
  }
}

/// Compares `api` with the routes of `router`, for a test that keeps them the same.
///
/// The paths of `api` are taken as they are, without its `servers`. For a document of a nested
/// router, pass that router before it is nested.
///
/// # Examples
///
/// ```rust
/// use tako::openapi::Difference;
/// use tako::openapi::utoipa::{differences, routes};
/// use tako::router::Router;
///
/// #[utoipa::path(get, path = "/users/{id}", params(("id" = u64, Path)), responses((status = 200)))]
/// async fn user() -> &'static str {
///   "user"
/// }
///
/// let mut router = Router::new();
/// let api = routes!(&mut router, user);
/// router.get("/openapi.json", || async { "{}" }).hidden();
/// assert_eq!(differences(&router, &api), []);
///
/// router.delete("/users/{id}", || async {});
/// let found = differences(&router, &api);
/// assert_eq!(found[0].to_string(), "DELETE /users/{id} is not documented");
/// ```
pub fn differences<M: Mode>(router: &Router<M>, api: &openapi::OpenApi) -> Vec<Difference> {
  let operations = (api.paths.paths.iter()).flat_map(|(path, item)| {
    let methods = [
      (Method::GET, &item.get),
      (Method::PUT, &item.put),
      (Method::POST, &item.post),
      (Method::DELETE, &item.delete),
      (Method::OPTIONS, &item.options),
      (Method::HEAD, &item.head),
      (Method::PATCH, &item.patch),
      (Method::TRACE, &item.trace),
    ];
    methods.into_iter().filter_map(move |(method, operation)| {
      let own = operation.as_ref()?.parameters.iter();
      let parameters = own.chain(&item.parameters).flatten();
      Some(Described {
        method,
        path: path.clone(),
        parameters: parameters.filter_map(|p| path_parameter(api, p)).collect(),
      })
    })
  });
  super::difference::differences(router, operations.collect())
}

/// The name of `parameter` if it is one of the path.
fn path_parameter(api: &openapi::OpenApi, parameter: &RefOr<Parameter>) -> Option<String> {
  let parameter = match parameter {
    RefOr::T(parameter) => parameter,
    RefOr::Ref(reference) => {
      let name = (reference.ref_location).strip_prefix("#/components/parameters/")?;
      match api.components.as_ref()?.parameters.get(name)? {
        RefOr::T(parameter) => parameter,
        RefOr::Ref(_) => return None,
      }
    }
  };
  matches!(parameter.parameter_in, ParameterIn::Path).then(|| parameter.name.clone())
}

/// Serves the spec as JSON.
///
/// # Examples
///
/// ```rust,no_run
/// use tako::openapi::utoipa::{OpenApi, OpenApiJson};
///
/// #[utoipa::path(get, path = "/health", responses((status = 200)))]
/// async fn health() -> &'static str {
///     "ok"
/// }
///
/// #[derive(OpenApi)]
/// #[openapi(paths(health))]
/// struct ApiDoc;
///
/// async fn openapi() -> OpenApiJson {
///     OpenApiJson(ApiDoc::openapi())
/// }
/// ```
pub struct OpenApiJson(pub openapi::OpenApi);

impl Responder for OpenApiJson {
  fn into_response(self) -> Response {
    Json(self.0).into_response()
  }
}

/// Serves the spec as YAML; needs the `utoipa-yaml` feature.
#[cfg(feature = "utoipa-yaml")]
pub struct OpenApiYaml(pub openapi::OpenApi);

#[cfg(feature = "utoipa-yaml")]
impl Responder for OpenApiYaml {
  fn into_response(self) -> Response {
    match self.0.to_yaml() {
      Ok(yaml) => {
        let content_type = http::HeaderValue::from_static("application/yaml");
        ([(http::header::CONTENT_TYPE, content_type)], yaml).into_response()
      }
      Err(err) => anyhow::Error::new(err).into_response(),
    }
  }
}
