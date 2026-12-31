//! `vespera` integration: an `OpenAPI` 3.1 spec built at runtime, for example from the
//! router's route metadata with [`generate_openapi_from_routes`].

pub use vespera_core::Contact;
pub use vespera_core::Example;
pub use vespera_core::Header;
pub use vespera_core::HttpMethod;
pub use vespera_core::Info;
pub use vespera_core::License;
pub use vespera_core::MediaType;
pub use vespera_core::OpenApi;
pub use vespera_core::OpenApiVersion;
pub use vespera_core::Operation;
pub use vespera_core::Parameter;
pub use vespera_core::ParameterLocation;
pub use vespera_core::PathItem;
pub use vespera_core::RequestBody;
pub use vespera_core::Response as VesperaResponse;
pub use vespera_core::Schema;
pub use vespera_core::SchemaRef;
pub use vespera_core::SchemaType;
pub use vespera_core::Server;
pub use vespera_core::ServerVariable;
pub use vespera_core::Tag;
pub use vespera_core::openapi;
pub use vespera_core::route;
pub use vespera_core::schema;

use super::Difference;
use super::PropertyType;
use super::difference::Described;
use crate::extractors::json::Json;
use crate::responder::Responder;
use crate::router::Mode;
use crate::router::Router;
use crate::types::Response;

/// Serves the spec as JSON.
///
/// # Examples
///
/// ```rust
/// use tako::openapi::vespera::{Info, VesperaOpenApiJson, generate_openapi_from_routes};
/// use tako::router::Router;
///
/// let mut router = Router::new();
/// router.get("/health", || async { "ok" }).summary("Health check");
///
/// let spec = generate_openapi_from_routes(&router, Info::default());
/// router
///   .get("/openapi.json", move || {
///     let spec = spec.clone();
///     async move { VesperaOpenApiJson(spec) }
///   })
///   .hidden();
/// ```
pub struct VesperaOpenApiJson(pub OpenApi);

impl Responder for VesperaOpenApiJson {
  fn into_response(self) -> Response {
    Json(self.0).into_response()
  }
}

/// Converts supported `OpenAPI` methods; `CONNECT` and extension methods return `None`.
///
/// # Examples
///
/// ```rust,ignore
/// use tako::openapi::vespera::http_method_to_vespera;
/// use http::Method;
///
/// let method = http_method_to_vespera(&Method::GET);
/// ```
pub fn http_method_to_vespera(method: &http::Method) -> Option<HttpMethod> {
  Some(match method.as_str() {
    "GET" => HttpMethod::Get,
    "POST" => HttpMethod::Post,
    "PUT" => HttpMethod::Put,
    "PATCH" => HttpMethod::Patch,
    "DELETE" => HttpMethod::Delete,
    "HEAD" => HttpMethod::Head,
    "OPTIONS" => HttpMethod::Options,
    "TRACE" => HttpMethod::Trace,
    _ => return None,
  })
}

pub fn parameter_location_to_vespera(loc: &super::ParameterLocation) -> ParameterLocation {
  match loc {
    super::ParameterLocation::Query => ParameterLocation::Query,
    super::ParameterLocation::Header => ParameterLocation::Header,
    super::ParameterLocation::Path => ParameterLocation::Path,
    super::ParameterLocation::Cookie => ParameterLocation::Cookie,
  }
}

pub fn route_openapi_to_operation(route: &super::RouteOpenApi) -> Operation {
  use std::collections::BTreeMap;

  let parameters: Vec<Parameter> = route
    .parameters
    .iter()
    .map(|p| Parameter {
      name: p.name.clone(),
      r#in: parameter_location_to_vespera(&p.location),
      description: p.description.clone(),
      required: Some(p.required || matches!(p.location, super::ParameterLocation::Path)),
      // Without a schema, the document would not be valid; an empty one allows any value.
      schema: Some(SchemaRef::Inline(Box::default())),
      example: None,
    })
    .collect();

  let responses: BTreeMap<String, VesperaResponse> = route
    .responses
    .iter()
    .map(|(status, desc)| {
      (
        status.to_string(),
        VesperaResponse {
          description: desc.clone(),
          headers: None,
          content: None,
        },
      )
    })
    .collect();

  let request_body = route.request_body.as_ref().map(|rb| {
    let mut content = BTreeMap::new();
    let schema = if rb.schema_properties.is_empty() {
      None
    } else {
      let mut properties = BTreeMap::new();
      for prop in &rb.schema_properties {
        properties.insert(
          prop.name.clone(),
          SchemaRef::Inline(Box::new(Schema {
            schema_type: Some(match prop.property_type {
              PropertyType::String => SchemaType::String,
              PropertyType::Integer => SchemaType::Integer,
              PropertyType::Number => SchemaType::Number,
              PropertyType::Boolean => SchemaType::Boolean,
              PropertyType::Array => SchemaType::Array,
              PropertyType::Object => SchemaType::Object,
            }),
            description: prop.description.clone(),
            ..Default::default()
          })),
        );
      }
      Some(SchemaRef::Inline(Box::new(Schema {
        schema_type: Some(SchemaType::Object),
        properties: Some(properties),
        ..Default::default()
      })))
    };
    content.insert(
      rb.content_type.clone(),
      MediaType {
        schema,
        example: None,
        examples: None,
      },
    );
    RequestBody {
      description: rb.description.clone(),
      required: Some(rb.required),
      content,
    }
  });

  let security = if route.security.is_empty() {
    None
  } else {
    Some(
      route
        .security
        .iter()
        .map(|s| {
          let mut map = std::collections::BTreeMap::new();
          map.insert(s.clone(), vec![]);
          map
        })
        .collect(),
    )
  };

  Operation {
    operation_id: route.operation_id.clone(),
    tags: if route.tags.is_empty() {
      None
    } else {
      Some(route.tags.clone())
    },
    summary: route.summary.clone(),
    description: route.description.clone(),
    parameters: if parameters.is_empty() {
      None
    } else {
      Some(parameters)
    },
    request_body,
    responses,
    security,
    deprecated: route.deprecated.then_some(true),
    external_docs: None,
    callbacks: None,
    servers: None,
  }
}

/// Builds a spec from the routes of `router` that carry `OpenAPI` metadata. A parameter of the
/// path that the metadata leaves out is a string, and an operation without responses gets a
/// `default` one, since the spec requires both.
/// Unsupported HTTP methods are omitted and logged as warnings with their method and path.
///
/// # Examples
///
/// ```rust,ignore
/// use tako::openapi::vespera::{generate_openapi_from_routes, Info};
/// use tako::router::Router;
///
/// let router = Router::new();
/// // ... add routes with `OpenAPI` metadata ...
///
/// let info = Info {
///     title: "My API".to_string(),
///     version: "1.0.0".to_string(),
///     ..Default::default()
/// };
///
/// let spec = generate_openapi_from_routes(&router, info);
/// ```
pub fn generate_openapi_from_routes<M: Mode>(router: &Router<M>, info: Info) -> OpenApi {
  use std::collections::BTreeMap;

  let routes = router.collect_openapi_routes();
  let mut paths: BTreeMap<String, PathItem> = BTreeMap::new();

  for (method, path, route_openapi) in routes {
    let Some(vespera_method) = http_method_to_vespera(&method) else {
      tracing::warn!(%method, %path, "skipping unsupported OpenAPI route method");
      continue;
    };
    let path = super::template(&path);
    let mut operation = route_openapi_to_operation(&route_openapi);
    complete(&mut operation, &path);

    let path_item = paths.entry(path).or_default();
    path_item.set_operation(vespera_method, operation);
  }

  OpenApi {
    openapi: OpenApiVersion::default(),
    info,
    servers: None,
    paths,
    components: None,
    security: None,
    tags: None,
    external_docs: None,
  }
}

/// Adds what the spec requires of an operation and its route's metadata left out.
fn complete(operation: &mut Operation, path: &str) {
  let described = path_parameters(operation.parameters.iter().flatten());
  let missing = (super::parameters(path).into_iter())
    .filter(|name| !described.iter().any(|known| known == name))
    .map(|name| Parameter {
      name: name.to_owned(),
      r#in: ParameterLocation::Path,
      description: None,
      required: Some(true),
      schema: Some(SchemaRef::Inline(Box::new(Schema {
        schema_type: Some(SchemaType::String),
        ..Default::default()
      }))),
      example: None,
    })
    .collect::<Vec<_>>();
  if !missing.is_empty() {
    let parameters = operation.parameters.get_or_insert_default();
    parameters.splice(0..0, missing);
  }
  if operation.responses.is_empty() {
    let any = VesperaResponse {
      description: "Any response".to_owned(),
      headers: None,
      content: None,
    };
    operation.responses.insert("default".to_owned(), any);
  }
}

fn path_parameters<'a>(parameters: impl Iterator<Item = &'a Parameter>) -> Vec<String> {
  (parameters.filter(|p| matches!(p.r#in, ParameterLocation::Path)))
    .map(|p| p.name.clone())
    .collect()
}

/// Compares `api` with the routes of `router`, for a test that keeps them the same. A document
/// from [`generate_openapi_from_routes`] lacks the routes without metadata.
///
/// The paths of `api` are taken as they are, without its `servers`. For a document of a nested
/// router, pass that router before it is nested.
pub fn differences<M: Mode>(router: &Router<M>, api: &OpenApi) -> Vec<Difference> {
  use http::Method;

  let operations = (api.paths.iter()).flat_map(|(path, item)| {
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
      Some(Described {
        method,
        path: path.clone(),
        parameters: path_parameters(own.chain(&item.parameters).flatten()),
      })
    })
  });
  super::difference::differences(router, operations.collect())
}
