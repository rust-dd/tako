use std::any::Any;
use std::sync::Arc;

use super::arbiter::SignalArbiter;
use super::rpc::RpcError;
use super::rpc::RpcHandler;
use super::rpc::RpcResult;

impl SignalArbiter {
  /// Registers the RPC handler for `id`, replacing any previous one.
  pub fn register_rpc<Req, Res, F, Fut>(&self, id: impl Into<String>, f: F)
  where
    Req: Send + Sync + 'static,
    Res: Send + Sync + 'static,
    F: Fn(Arc<Req>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Res> + Send + 'static,
  {
    let handler: RpcHandler = Arc::new(move |request: Arc<dyn Any + Send + Sync>| {
      let response = request.downcast::<Req>().map(&f);
      Box::pin(async move {
        let response = response.map_err(|_| RpcError::TypeMismatch)?.await;
        Ok(Arc::new(response) as Arc<dyn Any + Send + Sync>)
      })
    });
    self.inner.rpc.upsert_sync(id.into(), handler);
  }

  async fn respond<Req, Res>(&self, id: &str, req: Req) -> RpcResult<Arc<Res>>
  where
    Req: Send + Sync + 'static,
    Res: Send + Sync + 'static,
  {
    let entry = self.inner.rpc.get_async(id).await;
    let handler = RpcHandler::clone(&*entry.ok_or(RpcError::NoHandler)?);
    let response = handler(Arc::new(req)).await?;
    response
      .downcast::<Res>()
      .map_err(|_| RpcError::TypeMismatch)
  }

  /// Calls the RPC for `id`; `None` without a handler or when it has other types.
  pub async fn call_rpc_arc<Req, Res>(&self, id: impl AsRef<str>, req: Req) -> Option<Arc<Res>>
  where
    Req: Send + Sync + 'static,
    Res: Send + Sync + 'static,
  {
    self.respond(id.as_ref(), req).await.ok()
  }

  /// Like [`call_rpc_arc`](Self::call_rpc_arc), but gives the response itself or says why there
  /// is none.
  pub async fn call_rpc_result<Req, Res>(&self, id: impl AsRef<str>, req: Req) -> RpcResult<Res>
  where
    Req: Send + Sync + 'static,
    Res: Send + Sync + Clone + 'static,
  {
    let response = self.respond(id.as_ref(), req).await?;
    Ok(Arc::unwrap_or_clone(response))
  }

  /// [`call_rpc_result`](Self::call_rpc_result) without the reason.
  pub async fn call_rpc<Req, Res>(&self, id: impl AsRef<str>, req: Req) -> Option<Res>
  where
    Req: Send + Sync + 'static,
    Res: Send + Sync + Clone + 'static,
  {
    self.call_rpc_result::<Req, Res>(id, req).await.ok()
  }

  pub fn rpc_ids(&self) -> Vec<String> {
    let mut ids = Vec::new();
    self.inner.rpc.iter_sync(|k, _| {
      ids.push(k.clone());
      true
    });
    ids
  }
}
