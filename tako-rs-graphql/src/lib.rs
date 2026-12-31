#![cfg_attr(docsrs, feature(doc_cfg))]

//! `async-graphql` extractors, responders and WebSocket subscriptions.
//!
//! ```rust
//! use async_graphql::{EmptyMutation, EmptySubscription, Object, Schema};
//! use tako::graphql::{GraphQLRequest, GraphQLResponse};
//! use tako::router::Router;
//!
//! struct Query;
//!
//! #[Object]
//! impl Query {
//!     async fn hello(&self) -> &str {
//!         "Hello"
//!     }
//! }
//!
//! let schema = Schema::build(Query, EmptyMutation, EmptySubscription).finish();
//! let mut router = Router::new();
//! router.post("/graphql", async move |GraphQLRequest(request): GraphQLRequest| {
//!     GraphQLResponse(schema.execute(request).await)
//! });
//! ```
//!
//! A `DataLoader` belongs to one request: add it with `request.data(..)` before `execute`.

pub mod apq;
#[cfg(feature = "graphiql")]
#[cfg_attr(docsrs, doc(cfg(feature = "graphiql")))]
pub mod graphiql;

mod protocol;
mod request;
mod response;
#[cfg(feature = "ws")]
mod subscription;
#[cfg(feature = "ws")]
mod websocket;

#[cfg(feature = "graphiql")]
pub use graphiql::GraphiQL;
#[cfg(feature = "graphiql")]
pub use graphiql::graphiql;
pub use protocol::GraphQLProtocol;
pub use protocol::GraphQLProtocolRejection;
pub use request::GraphQLBatchRequest;
pub use request::GraphQLError;
pub use request::GraphQLOptions;
pub use request::GraphQLRequest;
pub use request::MAX_GRAPHQL_BODY_SIZE;
pub use request::attach_graphql_options;
pub use request::receive_graphql;
pub use request::receive_graphql_batch;
pub use response::GraphQLBatchResponse;
pub use response::GraphQLResponse;
#[cfg(feature = "ws")]
pub use subscription::GraphQLSubscription;
#[cfg(feature = "ws")]
pub use websocket::GraphQLWebSocket;
