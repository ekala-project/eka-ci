use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result};
use builder_proto::builder_service_server::BuilderServiceServer;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::TcpListenerStream;
use tokio_util::sync::CancellationToken;
use tracing::info;

use super::{BuilderGrpcService, BuilderRegistry};
use crate::config::GrpcConfig;

/// How long open tunnels get to close after cancellation.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Bind the gRPC listener and serve the builder service until `cancel`
/// fires. Binding happens before returning so address errors abort
/// startup instead of surfacing later in a background task.
pub async fn serve(
    config: &GrpcConfig,
    registry: BuilderRegistry,
    cancel: CancellationToken,
) -> Result<(SocketAddr, JoinHandle<()>)> {
    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("failed to bind gRPC listener on {}", config.listen))?;
    let addr = listener.local_addr()?;
    info!("Listening for gRPC builder registrations on {addr}");

    let service = BuilderGrpcService::new(registry, config.token.clone());
    let router =
        tonic::transport::Server::builder().add_service(BuilderServiceServer::new(service));
    let incoming = TcpListenerStream::new(listener);
    let shutdown = cancel.clone().cancelled_owned();
    let handle = tokio::spawn(async move {
        let server = router.serve_with_incoming_shutdown(incoming, shutdown);
        // Graceful shutdown waits for open tunnels, which builders hold
        // indefinitely; cap the wait so a connected builder can't stall
        // process shutdown.
        let grace = async {
            cancel.cancelled().await;
            tokio::time::sleep(SHUTDOWN_GRACE).await;
        };
        tokio::select! {
            result = server => {
                if let Err(e) = result {
                    tracing::error!("gRPC server failed: {e}");
                }
            },
            () = grace => info!("gRPC shutdown grace elapsed; closing builder tunnels"),
        }
    });
    Ok((addr, handle))
}

/// Serve the endpoint when `[grpc]` is configured; `None` otherwise.
/// Registration only: nothing is dispatched to builders that join, so
/// builds keep going through `nix-build`.
pub async fn start(
    config: Option<&GrpcConfig>,
    cancel: &CancellationToken,
) -> Result<Option<JoinHandle<()>>> {
    let Some(config) = config else {
        return Ok(None);
    };
    let (_addr, handle) = serve(config, BuilderRegistry::default(), cancel.clone()).await?;
    Ok(Some(handle))
}
