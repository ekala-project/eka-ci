//! End-to-end tests: a tonic client talks to the served endpoint.

use std::net::SocketAddr;
use std::time::Duration;

use builder_proto::builder_service_client::BuilderServiceClient;
use builder_proto::{BuilderMessage, Heartbeat, JoinRequest, builder_message};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::transport::Channel;
use tonic::{Code, Request};

use super::{BuilderRegistry, SESSION_METADATA_KEY, serve};
use crate::config::GrpcConfig;
use crate::secret::Redacted;

const TOKEN: &str = "join-token";

async fn start(token: Option<&str>) -> (SocketAddr, BuilderRegistry, CancellationToken) {
    let (addr, registry, cancel, _handle) = start_with_handle(token).await;
    (addr, registry, cancel)
}

async fn start_with_handle(
    token: Option<&str>,
) -> (
    SocketAddr,
    BuilderRegistry,
    CancellationToken,
    tokio::task::JoinHandle<()>,
) {
    let config = GrpcConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        token: token.map(|t| Redacted::new(t.to_string())),
    };
    let registry = BuilderRegistry::default();
    let cancel = CancellationToken::new();
    let (addr, handle) = serve(&config, registry.clone(), cancel.clone())
        .await
        .unwrap();
    (addr, registry, cancel, handle)
}

async fn client(addr: SocketAddr) -> BuilderServiceClient<Channel> {
    BuilderServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap()
}

fn join_request(token: Option<&str>) -> Request<JoinRequest> {
    let mut req = Request::new(JoinRequest {
        builder_id: "builder-1".to_string(),
        hostname: "host".to_string(),
        systems: vec!["x86_64-linux".to_string()],
        max_jobs: 4,
        ..Default::default()
    });
    if let Some(t) = token {
        let value = format!("Bearer {t}").parse().unwrap();
        req.metadata_mut().insert("authorization", value);
    }
    req
}

/// Open a tunnel with `session` and send one heartbeat. Dropping the
/// returned sender closes the builder side of the stream.
async fn open_tunnel(
    client: &mut BuilderServiceClient<Channel>,
    session: &str,
) -> mpsc::Sender<BuilderMessage> {
    let (tx, rx) = mpsc::channel(4);
    let mut tunnel = Request::new(ReceiverStream::new(rx));
    let session = session.parse().unwrap();
    tunnel.metadata_mut().insert(SESSION_METADATA_KEY, session);
    let heartbeat = BuilderMessage {
        message: Some(builder_message::Message::Heartbeat(Heartbeat {
            builder_id: "builder-1".to_string(),
            ..Default::default()
        })),
    };
    tx.send(heartbeat).await.unwrap();
    let inbound = client.open_tunnel(tunnel).await.unwrap();
    // Drain the scheduler side so the response stream stays polled.
    tokio::spawn(async move {
        let mut inbound = inbound.into_inner();
        while let Ok(Some(_)) = inbound.message().await {}
    });
    tx
}

/// Poll until the registry reports `n` connected builders.
async fn wait_connected(registry: &BuilderRegistry, n: usize) {
    for _ in 0..100 {
        if registry.connected_builders().await.len() == n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("registry never reached {n} connected builders");
}

#[tokio::test]
async fn client_can_join_and_open_tunnel() {
    let (addr, registry, cancel) = start(Some(TOKEN)).await;
    let mut client = client(addr).await;

    let resp = client.join(join_request(Some(TOKEN))).await.unwrap();
    let resp = resp.into_inner();
    assert_eq!(resp.builder_id, "builder-1");
    assert_eq!(resp.granted_max_jobs, 4);
    assert!(!resp.session_token.is_empty());

    let tx = open_tunnel(&mut client, &resp.session_token).await;
    wait_connected(&registry, 1).await;
    let connected = registry.connected_builders().await;
    assert_eq!(connected[0].hostname, "host");
    assert_eq!(connected[0].systems, vec!["x86_64-linux".to_string()]);

    drop(tx);
    wait_connected(&registry, 0).await;
    cancel.cancel();
}

#[tokio::test]
async fn join_rejects_missing_or_wrong_token() {
    let (addr, registry, cancel) = start(Some(TOKEN)).await;
    let mut client = client(addr).await;

    let err = client.join(join_request(None)).await.unwrap_err();
    assert_eq!(err.code(), Code::Unauthenticated);
    let err = client.join(join_request(Some("wrong"))).await.unwrap_err();
    assert_eq!(err.code(), Code::Unauthenticated);
    assert_eq!(registry.session_count().await, 0);
    cancel.cancel();
}

#[tokio::test]
async fn tunnel_requires_session_token() {
    let (addr, _registry, cancel) = start(None).await;
    let mut client = client(addr).await;

    let (_tx, rx) = mpsc::channel::<BuilderMessage>(1);
    let err = client
        .open_tunnel(Request::new(ReceiverStream::new(rx)))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Unauthenticated);
    cancel.cancel();
}

#[tokio::test]
async fn join_without_token_config_and_invalid_request() {
    let (addr, _registry, cancel) = start(None).await;
    let mut client = client(addr).await;

    assert!(client.join(join_request(None)).await.is_ok());
    let mut bad = join_request(None);
    bad.get_mut().systems.clear();
    let err = client.join(bad).await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    cancel.cancel();
}

#[tokio::test]
async fn open_tunnel_does_not_block_shutdown() {
    let (addr, registry, cancel, handle) = start_with_handle(None).await;
    let mut client = client(addr).await;
    let resp = client.join(join_request(None)).await.unwrap().into_inner();
    let _tx = open_tunnel(&mut client, &resp.session_token).await;
    wait_connected(&registry, 1).await;

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("gRPC server did not stop after cancellation")
        .unwrap();
}
