//! In-memory registry of builders that joined over gRPC.
//!
//! A `Join` creates a session keyed by a random session token. The
//! builder then opens its tunnel presenting that token; the session is
//! removed when the tunnel closes. Sessions that never open a tunnel
//! expire after [`PENDING_SESSION_TTL`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use builder_proto::{JoinRequest, SchedulerMessage};
use tokio::sync::{Mutex, mpsc};
use tonic::Status;

/// How long a session may stay joined without opening a tunnel.
pub const PENDING_SESSION_TTL: Duration = Duration::from_secs(300);

/// Upper bound on concurrent sessions, to bound memory use.
pub const MAX_SESSIONS: usize = 1024;

pub type TaskSender = mpsc::Sender<Result<SchedulerMessage, Status>>;

/// Capabilities a builder announced on `Join`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuilderInfo {
    pub builder_id: String,
    pub hostname: String,
    pub systems: Vec<String>,
    pub max_jobs: u32,
    pub supported_features: Vec<String>,
    pub mandatory_features: Vec<String>,
    pub nix_version: String,
    pub store_dir: String,
}

impl From<JoinRequest> for BuilderInfo {
    fn from(req: JoinRequest) -> Self {
        Self {
            builder_id: req.builder_id,
            hostname: req.hostname,
            systems: req.systems,
            max_jobs: req.max_jobs,
            supported_features: req.supported_features,
            mandatory_features: req.mandatory_features,
            nix_version: req.nix_version,
            store_dir: req.store_dir,
        }
    }
}

struct Session {
    info: BuilderInfo,
    joined_at: Instant,
    /// Set once the tunnel is open. Held for future dispatch; nothing
    /// sends on it yet.
    #[allow(dead_code)]
    tunnel: Option<TaskSender>,
}

/// Shared registry of builder sessions.
#[derive(Clone, Default)]
pub struct BuilderRegistry {
    sessions: Arc<Mutex<HashMap<String, Session>>>,
}

impl BuilderRegistry {
    /// Record a joined builder and return its session token. A previous
    /// session for the same `builder_id` is replaced.
    pub async fn join(&self, info: BuilderInfo) -> Result<String, Status> {
        let mut sessions = self.sessions.lock().await;
        let now = Instant::now();
        sessions.retain(|_, s| {
            s.info.builder_id != info.builder_id
                && (s.tunnel.is_some() || now.duration_since(s.joined_at) < PENDING_SESSION_TTL)
        });
        if sessions.len() >= MAX_SESSIONS {
            return Err(Status::resource_exhausted("too many builder sessions"));
        }
        let token = uuid::Uuid::new_v4().to_string();
        sessions.insert(
            token.clone(),
            Session {
                info,
                joined_at: now,
                tunnel: None,
            },
        );
        Ok(token)
    }

    /// Attach a tunnel to a joined session. Fails if the token is
    /// unknown or a tunnel is already open for it.
    pub async fn attach_tunnel(&self, token: &str, tx: TaskSender) -> Result<BuilderInfo, Status> {
        let mut sessions = self.sessions.lock().await;
        let session = sessions
            .get_mut(token)
            .ok_or_else(|| Status::unauthenticated("unknown or expired session token"))?;
        if session.tunnel.is_some() {
            return Err(Status::already_exists("tunnel already open for session"));
        }
        session.tunnel = Some(tx);
        Ok(session.info.clone())
    }

    /// Remove a session (called when its tunnel closes).
    pub async fn remove(&self, token: &str) -> Option<BuilderInfo> {
        self.sessions.lock().await.remove(token).map(|s| s.info)
    }

    /// Builders with an open tunnel.
    pub async fn connected_builders(&self) -> Vec<BuilderInfo> {
        let sessions = self.sessions.lock().await;
        sessions
            .values()
            .filter(|s| s.tunnel.is_some())
            .map(|s| s.info.clone())
            .collect()
    }

    /// Number of sessions, joined or connected.
    pub async fn session_count(&self) -> usize {
        self.sessions.lock().await.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: &str) -> BuilderInfo {
        BuilderInfo::from(JoinRequest {
            builder_id: id.to_string(),
            systems: vec!["x86_64-linux".to_string()],
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn join_attach_remove() {
        let reg = BuilderRegistry::default();
        let token = reg.join(info("a")).await.unwrap();
        assert!(reg.connected_builders().await.is_empty());

        let (tx, _rx) = mpsc::channel(1);
        reg.attach_tunnel(&token, tx.clone()).await.unwrap();
        assert_eq!(reg.connected_builders().await, vec![info("a")]);
        assert!(reg.attach_tunnel(&token, tx).await.is_err());

        assert_eq!(reg.remove(&token).await, Some(info("a")));
        assert_eq!(reg.session_count().await, 0);
    }

    #[tokio::test]
    async fn rejoin_replaces_previous_session() {
        let reg = BuilderRegistry::default();
        let first = reg.join(info("a")).await.unwrap();
        let second = reg.join(info("a")).await.unwrap();
        assert_eq!(reg.session_count().await, 1);
        let (tx, _rx) = mpsc::channel(1);
        assert!(reg.attach_tunnel(&first, tx.clone()).await.is_err());
        assert!(reg.attach_tunnel(&second, tx).await.is_ok());
    }

    #[tokio::test]
    async fn unknown_token_is_unauthenticated() {
        let reg = BuilderRegistry::default();
        let (tx, _rx) = mpsc::channel(1);
        let err = reg.attach_tunnel("nope", tx).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
    }
}
