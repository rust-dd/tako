use futures_util::stream;
use tako::extractors::state::State;
use tako::grpc::GrpcDeadline;
use tako::grpc::GrpcRequest;
use tako::grpc::GrpcResponse;
use tako::grpc::GrpcServerStream;
use tako::grpc::GrpcStatus;
use tako::grpc::GrpcStatusCode;
use tako::queue::EnqueueError;
use tako::queue::Queue;
use tako::responder::Responder;
use tako::router::Router;
use tako::server::DrainSignal;

use crate::jobs::WRITE;
use crate::messages::CreateReport;
use crate::messages::Report;
use crate::messages::ReportId;
use crate::messages::State as Progress;
use crate::reports::Reports;

fn missing() -> GrpcStatus {
  GrpcStatus::error(GrpcStatusCode::NotFound, "no report has this id")
}

async fn create(
  State(reports): State<Reports>,
  State(queue): State<Queue>,
  request: GrpcRequest<CreateReport>,
) -> Result<GrpcResponse<Report>, GrpcStatus> {
  let CreateReport { id, pages } = request.message;
  if id.is_empty() || !(1..=100).contains(&pages) {
    return Err(GrpcStatus::error(
      GrpcStatusCode::InvalidArgument,
      "a report has an id and 1 to 100 pages",
    ));
  }
  let report = Report {
    id: id.clone(),
    pages,
    ..Report::default()
  };
  if let Err(known) = reports.add(report.clone()) {
    return Ok(GrpcResponse::ok(known));
  }
  if let Err(error) = queue.push(WRITE, &id).await {
    reports.remove(&id);
    let code = match error {
      EnqueueError::Capacity(_) => GrpcStatusCode::ResourceExhausted,
      _ => GrpcStatusCode::Unavailable,
    };
    return Err(GrpcStatus::error(code, "no report can be started now"));
  }
  Ok(GrpcResponse::ok(report))
}

async fn get(
  State(reports): State<Reports>,
  request: GrpcRequest<ReportId>,
) -> Result<GrpcResponse<Report>, GrpcStatus> {
  let report = reports.watch(&request.message.id).ok_or_else(missing)?;
  let report = report.borrow().clone();
  Ok(GrpcResponse::ok(report))
}

async fn watch(
  State(reports): State<Reports>,
  State(drain): State<DrainSignal>,
  deadline: Option<GrpcDeadline>,
  request: GrpcRequest<ReportId>,
) -> Result<impl Responder, GrpcStatus> {
  let mut report = reports.watch(&request.message.id).ok_or_else(missing)?;
  report.mark_changed();
  let drain = DrainSignal::clone(&drain);
  let changes = stream::unfold(Some(report), move |report| {
    let drain = drain.clone();
    async move {
      let mut report = report?;
      let changed = tokio::select! {
        changed = report.changed() => changed.is_ok(),
        () = drain.begun() => false,
      };
      if !changed {
        let ends = GrpcStatus::error(GrpcStatusCode::Unavailable, "watch the report again");
        return Some((Err(ends), None));
      }
      let now = report.borrow_and_update().clone();
      let over = matches!(now.state(), Progress::Done | Progress::Failed);
      Some((Ok(now), (!over).then_some(report)))
    }
  });
  Ok(GrpcServerStream::new(changes).with_deadline(deadline))
}

/// The service without its listener, so that a test can use the same router.
pub fn router(reports: Reports, queue: Queue, drain: DrainSignal) -> Router {
  let mut router = Router::new();
  router.with_state(reports);
  router.with_state(queue);
  router.with_state(drain);
  router.post("/reports.Reports/Create", create);
  router.post("/reports.Reports/Get", get);
  router.post("/reports.Reports/Watch", watch);
  router
}
