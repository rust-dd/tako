use async_graphql::BatchRequest as GqlBatchRequest;
use async_graphql::Name;
use async_graphql::http::MultipartOptions;
use async_graphql::parser::types::OperationType;
use http::HeaderValue;
use http::Method;
use http::StatusCode;
use http::header::ALLOW;
use percent_encoding::percent_decode_str;

use crate::extractors::FromRequest;
use crate::extractors::body::BodyLimit;
use crate::extractors::body::BodyReadError;
use crate::extractors::body::collect_up_to;
use crate::responder::Responder;
use crate::types::Request;
use crate::types::Response;

/// Extracts one `GraphQL` request from a GET query string, which must hold no mutation, or a
/// POST body.
pub struct GraphQLRequest(pub async_graphql::Request);

impl GraphQLRequest {
  pub fn into_inner(self) -> async_graphql::Request {
    self.0
  }
}

/// Extracts a batch of `GraphQL` requests; a GET query string yields a batch of one.
pub struct GraphQLBatchRequest(pub GqlBatchRequest);

impl GraphQLBatchRequest {
  pub fn into_inner(self) -> GqlBatchRequest {
    self.0
  }
}

/// Protocol ceiling for POST bodies; the request's [`BodyLimit`] may impose a smaller cap.
pub const MAX_GRAPHQL_BODY_SIZE: usize = 4 * 1024 * 1024;

/// Rejection of a `GraphQL` HTTP request, answered with a 400, 405, 408, 413, 415 or 503.
#[derive(Debug)]
#[non_exhaustive]
pub enum GraphQLError {
  BodyRead(String),
  /// The declared or streamed body exceeds [`BodyLimit`] or [`MAX_GRAPHQL_BODY_SIZE`].
  BodyTooLarge,
  /// The body was over the memory budget or arrived too slowly.
  Refused(BodyReadError),
  Parse(String),
  UnsupportedMediaType(String),
  /// A GET asks for a mutation, which any page could then make a browser send.
  MutationOverGet,
}

/// Per-request options for the `GraphQL` extractors, set with [`attach_graphql_options`].
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct GraphQLOptions {
  pub multipart: MultipartOptions,
}

impl GraphQLOptions {
  #[must_use]
  pub fn multipart(mut self, options: MultipartOptions) -> Self {
    self.multipart = options;
    self
  }
}

impl std::fmt::Display for GraphQLError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::BodyRead(error) => write!(f, "Failed to read body: {error}"),
      Self::BodyTooLarge => f.write_str("GraphQL body exceeds the configured limit"),
      Self::Refused(error) => error.fmt(f),
      Self::Parse(error) => write!(f, "Invalid request: {error}"),
      Self::UnsupportedMediaType(content_type) => {
        write!(f, "Unsupported GraphQL content-type: {content_type}")
      }
      Self::MutationOverGet => f.write_str("A GraphQL mutation needs a POST request"),
    }
  }
}

impl std::error::Error for GraphQLError {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    match self {
      Self::Refused(error) => Some(error),
      _ => None,
    }
  }
}

impl Responder for GraphQLError {
  fn into_response(self) -> Response {
    let message = self.to_string();
    let status = match self {
      Self::Refused(error) => return error.into_response(),
      Self::BodyRead(_) | Self::Parse(_) => StatusCode::BAD_REQUEST,
      Self::BodyTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
      Self::UnsupportedMediaType(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
      Self::MutationOverGet => {
        let allow = [(ALLOW, HeaderValue::from_static("POST"))];
        let response = (StatusCode::METHOD_NOT_ALLOWED, allow, message).into_response();
        return crate::responder::FrameworkGenerated::mark(response);
      }
    };
    crate::responder::FrameworkGenerated::mark((status, message).into_response())
  }
}

enum BodyFormat {
  Json,
  Raw,
  Multipart,
}

/// Rejects unsupported content before the body is buffered.
fn check_content_type(raw: &str) -> Result<BodyFormat, GraphQLError> {
  let raw = raw.trim();
  if raw.is_empty() {
    return Err(GraphQLError::UnsupportedMediaType("<missing>".to_string()));
  }
  let essence = raw.split(';').next().unwrap_or("").trim();
  let is = |name: &str| essence.eq_ignore_ascii_case(name);
  if is("application/json") || is("application/graphql-response+json") {
    Ok(BodyFormat::Json)
  } else if is("application/graphql") {
    Ok(BodyFormat::Raw)
  } else if is("multipart/form-data") {
    Ok(BodyFormat::Multipart)
  } else {
    Err(GraphQLError::UnsupportedMediaType(raw.to_string()))
  }
}

/// Tries one request first: the batch type copies the body into a tree of values, to try both of
/// its forms on that.
fn parse_json(body: &[u8]) -> serde_json::Result<GqlBatchRequest> {
  if body.trim_ascii_start().first() == Some(&b'{')
    && let Ok(request) = serde_json::from_slice(body)
  {
    return Ok(GqlBatchRequest::Single(request));
  }
  serde_json::from_slice(body)
}

fn resolve_opts(req: &Request) -> MultipartOptions {
  crate::state::configured(req.extensions(), |opts: &GraphQLOptions| opts.multipart)
    .unwrap_or_default()
}

fn parse_get_request(req: &Request) -> Result<async_graphql::Request, GraphQLError> {
  let qs = req.uri().query().unwrap_or("");
  let mut request = async_graphql::http::parse_query_string(qs)
    .map_err(|error| GraphQLError::Parse(error.to_string()))?;
  // async-graphql reads it from `operation_name` only.
  let name = qs
    .split('&')
    .find_map(|pair| pair.strip_prefix("operationName="));
  if let Some(name) = name.filter(|name| !name.is_empty()) {
    let name = percent_decode_str(name).decode_utf8_lossy();
    request.operation_name = Some(name.into_owned());
  }
  if request.query.is_empty() {
    // `apq::process` finds the query, and refuses a mutation then.
    request.data.insert(OverGet);
  } else if is_mutation(&mut request) {
    return Err(GraphQLError::MutationOverGet);
  }
  Ok(request)
}

/// In the data of a GET that names no query.
pub(super) struct OverGet;

/// Whether `request` runs a mutation. One that does not parse is left to its schema.
pub(super) fn is_mutation(request: &mut async_graphql::Request) -> bool {
  let name = request.operation_name.take();
  let mutates = request.parsed_query().is_ok_and(|document| {
    document.operations.iter().any(|(own, operation)| {
      operation.node.ty == OperationType::Mutation
        && (name.is_none() || own.map(Name::as_str) == name.as_deref())
    })
  });
  request.operation_name = name;
  mutates
}

async fn read_body_bytes(req: &mut Request) -> Result<bytes::Bytes, GraphQLError> {
  let limit = req
    .extensions()
    .get::<BodyLimit>()
    .copied()
    .unwrap_or_default()
    .0
    .map_or(MAX_GRAPHQL_BODY_SIZE, |limit| {
      limit.min(MAX_GRAPHQL_BODY_SIZE)
    });
  collect_up_to(req, Some(limit))
    .await
    .map_err(|error| match error {
      BodyReadError::TooLarge => GraphQLError::BodyTooLarge,
      BodyReadError::Read(error) => GraphQLError::BodyRead(error),
      error => GraphQLError::Refused(error),
    })
}

impl<'a> FromRequest<'a> for GraphQLRequest {
  type Error = GraphQLError;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move {
      let opts = resolve_opts(req);
      receive_graphql(req, opts).await.map(GraphQLRequest)
    }
  }
}

/// Sets the options the `GraphQL` extractors use for this request, e.g. from a middleware.
pub fn attach_graphql_options(req: &mut Request, opts: GraphQLOptions) {
  req.extensions_mut().insert(opts);
}

/// Reads one `GraphQL` request from a GET query string or a POST body with `opts`.
pub async fn receive_graphql(
  req: &mut Request,
  opts: MultipartOptions,
) -> Result<async_graphql::Request, GraphQLError> {
  receive_graphql_batch(req, opts)
    .await?
    .into_single()
    .map_err(|e| GraphQLError::Parse(e.to_string()))
}

/// Reads a batch of `GraphQL` requests with `opts`; a GET query string yields a batch of one.
pub async fn receive_graphql_batch(
  req: &mut Request,
  opts: MultipartOptions,
) -> Result<GqlBatchRequest, GraphQLError> {
  if matches!(*req.method(), Method::GET | Method::HEAD) {
    let single = parse_get_request(req)?;
    return Ok(GqlBatchRequest::Single(single));
  }
  let content_type = req.headers().get(http::header::CONTENT_TYPE).cloned();
  let content_type = content_type
    .as_ref()
    .and_then(|value| value.to_str().ok())
    .unwrap_or_default();
  let format = check_content_type(content_type)?;
  let body = read_body_bytes(req).await?;
  if body.is_empty() {
    return Err(GraphQLError::Parse("empty request body".to_string()));
  }
  if matches!(format, BodyFormat::Json | BodyFormat::Raw) && content_type != "application/json" {
    content_type.parse::<mime::Mime>().map_err(|error| {
      GraphQLError::Parse(async_graphql::ParseRequestError::from(error).to_string())
    })?;
  }
  match format {
    BodyFormat::Json => parse_json(&body).map_err(|error| {
      GraphQLError::Parse(
        async_graphql::ParseRequestError::InvalidRequest(Box::new(error)).to_string(),
      )
    }),
    BodyFormat::Raw => String::from_utf8(body.to_vec())
      .map(|query| GqlBatchRequest::Single(async_graphql::Request::new(query)))
      .map_err(|error| GraphQLError::Parse(format!("GraphQL query must be UTF-8: {error}"))),
    BodyFormat::Multipart => {
      let reader = futures_util::io::Cursor::new(body);
      async_graphql::http::receive_batch_body(Some(content_type), reader, opts)
        .await
        .map_err(|e| GraphQLError::Parse(e.to_string()))
    }
  }
}

impl<'a> FromRequest<'a> for GraphQLBatchRequest {
  type Error = GraphQLError;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move {
      let opts = resolve_opts(req);
      receive_graphql_batch(req, opts)
        .await
        .map(GraphQLBatchRequest)
    }
  }
}
