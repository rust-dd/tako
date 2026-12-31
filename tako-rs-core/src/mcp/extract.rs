use futures_util::FutureExt;
use http::request::Parts;
use rmcp::ErrorData;
use rmcp::handler::server::common::AsRequestContext;
use rmcp::handler::server::common::FromContextPart;

use crate::extractors::FromRequestParts;
use crate::responder::Responder;

/// A tool or prompt argument that a tako extractor reads from the HTTP request, such as
/// `Extract(State(db)): Extract<State<Db>>`. The extractor must not wait.
#[derive(Clone, Copy, Debug)]
pub struct Extract<T>(pub T);

impl<C, T> FromContextPart<C> for Extract<T>
where
  C: AsRequestContext,
  T: for<'a> FromRequestParts<'a>,
{
  fn from_context_part(context: &mut C) -> Result<Self, ErrorData> {
    let extensions = &mut context.as_request_context_mut().extensions;
    let extracted = extensions
      .get_mut::<Parts>()
      .and_then(|parts| T::from_request_parts(parts).now_or_never());
    let refusal = match extracted {
      Some(Ok(value)) => return Ok(Self(value)),
      Some(Err(error)) => Some(error.into_response()),
      None => None,
    };
    if let Some(mut response) = refusal.filter(|response| response.status().is_client_error()) {
      let text = response.body_mut().take_buffered().unwrap_or_default();
      let text = String::from_utf8_lossy(&text).into_owned();
      return Err(ErrorData::invalid_request(text, None));
    }
    let name = std::any::type_name::<T>();
    tracing::error!("an MCP tool cannot extract {name}");
    Err(ErrorData::internal_error("Internal error", None))
  }
}
