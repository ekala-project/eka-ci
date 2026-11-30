use std::pin::Pin;

use builder_proto::builder_message::Message;
use builder_proto::builder_service_server::BuilderService;
use builder_proto::{
    BuilderMessage, JoinRequest, JoinResponse, LogAck, LogChunk, SchedulerMessage,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataMap;
use tonic::{Request, Response, Status, Streaming};
use tracing::{debug, info, warn};

use super::registry::{BuilderInfo, BuilderRegistry};
use crate::secret::Redacted;

/// Metadata key carrying the session token on `OpenTunnel`.
pub const SESSION_METADATA_KEY: &str = "x-ekaci-session";

type GrpcResult<T> = Result<Response<T>, Status>;
type ResponseStream =
    Pin<Box<dyn tokio_stream::Stream<Item = Result<SchedulerMessage, Status>> + Send>>;

/// gRPC service implementation hosted by the scheduler.
///
/// Registration only: builders `Join` (authenticated with the shared
/// token when one is configured) and hold an `OpenTunnel` stream open,
/// which keeps them in the [`BuilderRegistry`]. No builds are
/// dispatched over the tunnel yet; builds still go through `nix-build`.
pub struct BuilderGrpcService {
    registry: BuilderRegistry,
    token: Option<Redacted<String>>,
}

impl BuilderGrpcService {
    pub fn new(registry: BuilderRegistry, token: Option<Redacted<String>>) -> Self {
        Self { registry, token }
    }

    fn check_join_auth(&self, metadata: &MetadataMap) -> Result<(), Status> {
        let Some(expected) = &self.token else {
            return Ok(());
        };
        let presented = metadata
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| Status::unauthenticated("missing bearer token"))?;
        if constant_time_eq(presented.as_bytes(), expected.expose().as_bytes()) {
            Ok(())
        } else {
            Err(Status::unauthenticated("invalid bearer token"))
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn validate_join(req: &JoinRequest) -> Result<(), Status> {
    if req.builder_id.trim().is_empty() {
        return Err(Status::invalid_argument("builder_id is required"));
    }
    if req.systems.is_empty() {
        return Err(Status::invalid_argument("at least one system is required"));
    }
    Ok(())
}

fn session_token(metadata: &MetadataMap) -> Result<String, Status> {
    metadata
        .get(SESSION_METADATA_KEY)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .ok_or_else(|| Status::unauthenticated("missing x-ekaci-session metadata"))
}

/// Read builder messages until the stream ends, then drop the session.
async fn drive_tunnel(
    mut stream: Streaming<BuilderMessage>,
    registry: BuilderRegistry,
    token: String,
    info: BuilderInfo,
) {
    loop {
        match stream.message().await {
            Ok(Some(msg)) => handle_builder_message(&info, msg),
            Ok(None) => break,
            Err(status) => {
                debug!("builder '{}' tunnel error: {status}", info.builder_id);
                break;
            },
        }
    }
    registry.remove(&token).await;
    info!("builder '{}' disconnected", info.builder_id);
}

fn handle_builder_message(info: &BuilderInfo, msg: BuilderMessage) {
    match msg.message {
        Some(Message::Heartbeat(hb)) if hb.builder_id != info.builder_id => {
            warn!(
                "builder '{}' sent heartbeat for '{}'; ignoring",
                info.builder_id, hb.builder_id
            );
        },
        Some(Message::Heartbeat(hb)) => {
            debug!(
                "builder '{}' heartbeat: load1={:.1} active_builds={}",
                info.builder_id, hb.load1, hb.active_builds
            );
        },
        Some(Message::BuildReport(report)) => {
            warn!(
                "builder '{}' sent build report {} but gRPC dispatch is not implemented; ignoring",
                info.builder_id, report.build_id
            );
        },
        None => {},
    }
}

#[tonic::async_trait]
impl BuilderService for BuilderGrpcService {
    type OpenTunnelStream = ResponseStream;

    async fn join(&self, request: Request<JoinRequest>) -> GrpcResult<JoinResponse> {
        self.check_join_auth(request.metadata())?;
        let req = request.into_inner();
        validate_join(&req)?;
        info!(
            "builder '{}' ({}) joined with systems={:?}, max_jobs={}",
            req.builder_id, req.hostname, req.systems, req.max_jobs
        );
        let builder_id = req.builder_id.clone();
        let granted_max_jobs = req.max_jobs;
        let session_token = self.registry.join(BuilderInfo::from(req)).await?;
        Ok(Response::new(JoinResponse {
            builder_id,
            session_token,
            granted_max_jobs,
        }))
    }

    async fn open_tunnel(
        &self,
        request: Request<Streaming<BuilderMessage>>,
    ) -> GrpcResult<Self::OpenTunnelStream> {
        let token = session_token(request.metadata())?;
        let (tx, rx) = mpsc::channel(64);
        let info = self.registry.attach_tunnel(&token, tx).await?;
        info!("builder '{}' tunnel opened", info.builder_id);

        let stream = request.into_inner();
        let registry = self.registry.clone();
        tokio::spawn(drive_tunnel(stream, registry, token, info));

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn stream_log(&self, _request: Request<Streaming<LogChunk>>) -> GrpcResult<LogAck> {
        Err(Status::unimplemented(
            "log streaming requires gRPC build dispatch, which is not implemented",
        ))
    }
}
