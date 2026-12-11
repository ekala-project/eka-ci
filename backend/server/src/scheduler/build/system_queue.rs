use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use super::{BuildRequest, Builder, Platform};
use crate::metrics::BuildMetrics;

type SystemName = String;

pub struct PlatformQueue {
    platform: Platform,
    builders: HashMap<SystemName, Builder>,
    /// Used to schedule builds with `preferLocalBuild`
    /// This is done to prevent expensive fetches which get downloaded
    /// on remote machines, then get uploaded to the builder
    local_builder: Option<Builder>,
    /// Dedicated builder for Fixed-Output Derivations (FODs)
    /// FODs are fetches (fetchurl, fetchgit, etc.) that have a known output hash
    fod_builder: Option<Builder>,
    metrics: Arc<BuildMetrics>,
}

impl PlatformQueue {
    pub fn new(platform: Platform, metrics: Arc<BuildMetrics>) -> Self {
        Self {
            platform,
            builders: HashMap::new(),
            local_builder: None,
            fod_builder: None,
            metrics,
        }
    }

    pub async fn add_builder(&mut self, builder: Builder) {
        if !builder.is_available().await {
            // Keep it: the circuit breaker holds builds back until a
            // recovery probe reaches it.
            warn!(
                "{} could not be reached; it gets builds once a recovery probe succeeds",
                builder.builder_name
            );
            builder
                .circuit_breaker
                .mark_unreachable(&builder.builder_name)
                .await;
        }

        if builder.is_local() {
            self.local_builder = Some(builder);
        } else {
            self.builders.insert(builder.builder_name.clone(), builder);
        }
    }

    pub async fn add_fod_builder(&mut self, builder: Builder) {
        self.fod_builder = Some(builder);
    }

    pub fn run(self, cancellation_token: CancellationToken) -> mpsc::Sender<BuildRequest> {
        let (tx, rx) = mpsc::channel(1000);

        tokio::spawn(async move {
            self.loop_all_builds(rx, cancellation_token).await;
        });

        tx
    }

    pub async fn spawn_builder_loop(
        &self,
        builder_name: &str,
        maybe_builder: Option<Builder>,
        cancellation_token: &CancellationToken,
    ) -> Option<mpsc::Sender<BuildRequest>> {
        if let Some(builder) = maybe_builder {
            let mut builders = HashMap::new();
            builders.insert(builder_name.to_string(), builder);
            return Some(self.spawn_builders_loop(builders, cancellation_token).await);
        }

        None
    }

    pub async fn spawn_builders_loop(
        &self,
        builders: HashMap<SystemName, Builder>,
        cancellation_token: &CancellationToken,
    ) -> mpsc::Sender<BuildRequest> {
        let (tx, rx) = mpsc::channel(100);
        let platform_clone = self.platform.clone();
        let metrics_clone = self.metrics.clone();
        let cancel_clone = cancellation_token.clone();

        tokio::spawn(async move {
            loop_builds(builders, rx, platform_clone, metrics_clone, cancel_clone).await;
        });

        tx
    }

    pub async fn loop_all_builds(
        mut self,
        mut receiver: mpsc::Receiver<BuildRequest>,
        cancellation_token: CancellationToken,
    ) {
        let features = self.feature_sets();
        let recorder_sender = self.any_recorder_sender();
        let routes = self.spawn_routes(&cancellation_token).await;

        while let Some(Some(work)) = cancellation_token
            .run_until_cancelled(receiver.recv())
            .await
        {
            if !features.iter().any(|f| f.can_build(&work.0)) {
                report_unsatisfiable(recorder_sender.as_ref(), &work);
                continue;
            }
            let Some(tx) = routes.route(&work.0) else {
                error!(
                    "No builder can take {:?} on {}",
                    work.0.drv_path, self.platform
                );
                continue;
            };
            if let Err(e) = tx.send(work).await {
                error!("Builder channel closed: {:?}", e);
                break;
            }
        }

        info!("PlatformQueue service shutdown gracefully");
    }

    /// The feature sets of every builder on this platform.
    fn feature_sets(&self) -> Vec<FeatureSet> {
        self.fod_builder
            .iter()
            .chain(self.local_builder.iter())
            .chain(self.builders.values())
            .map(|b| FeatureSet {
                supported: b.supported_features.clone(),
                mandatory: b.mandatory_features.clone(),
            })
            .collect()
    }

    /// A recorder sender from any builder (they all share the same one).
    fn any_recorder_sender(
        &self,
    ) -> Option<mpsc::Sender<crate::scheduler::recorder::RecorderTask>> {
        self.fod_builder
            .iter()
            .chain(self.local_builder.iter())
            .chain(self.builders.values())
            .next()
            .map(|b| b.recorder_sender().clone())
    }

    /// Start the FOD, local and remote builder loops that exist.
    async fn spawn_routes(&mut self, cancellation_token: &CancellationToken) -> Routes {
        let fod = self.fod_builder.take();
        let local = self.local_builder.take();
        let fod = self
            .spawn_builder_loop("localhost_fod", fod, cancellation_token)
            .await;
        let local = self
            .spawn_builder_loop("localhost", local, cancellation_token)
            .await;
        let remote = if self.builders.is_empty() {
            None
        } else {
            let builders = std::mem::take(&mut self.builders);
            Some(self.spawn_builders_loop(builders, cancellation_token).await)
        };
        Routes { fod, local, remote }
    }
}

/// The builder loops a platform's builds can go to.
struct Routes {
    fod: Option<mpsc::Sender<BuildRequest>>,
    local: Option<mpsc::Sender<BuildRequest>>,
    remote: Option<mpsc::Sender<BuildRequest>>,
}

impl Routes {
    /// Where a drv is built: a FOD on the FOD builder if there is one; with
    /// both local and remote builders, `preferLocalBuild` drvs locally and
    /// the rest remotely; otherwise on whichever of the two exists.
    fn route(&self, drv: &crate::db::model::Drv) -> Option<&mpsc::Sender<BuildRequest>> {
        if drv.is_fod {
            if let Some(fod) = &self.fod {
                return Some(fod);
            }
        }
        match (&self.local, &self.remote) {
            (Some(local), Some(_)) if drv.prefer_local_build => Some(local),
            (_, Some(remote)) => Some(remote),
            (Some(local), None) => Some(local),
            (None, None) => None,
        }
    }
}

/// One builder's supported and mandatory system features.
struct FeatureSet {
    supported: Vec<String>,
    mandatory: Vec<String>,
}

impl FeatureSet {
    /// Whether this builder offers every feature `drv` requires, and the
    /// drv requires one of its mandatory features (if it has any).
    fn can_build(&self, drv: &crate::db::model::Drv) -> bool {
        let required: Vec<String> = drv
            .required_system_features
            .as_ref()
            .map(|s| s.split(',').map(|x| x.trim().to_string()).collect())
            .unwrap_or_default();
        if !self.mandatory.is_empty() && !required.iter().any(|r| self.mandatory.contains(r)) {
            return false;
        }
        required.iter().all(|r| self.supported.contains(r))
    }
}

/// Mark a drv no builder can build as `UnsatisfiableRequirements`. (Ingress
/// already rejects such drvs; this covers anything that slips through.)
fn report_unsatisfiable(
    recorder_sender: Option<&mpsc::Sender<crate::scheduler::recorder::RecorderTask>>,
    work: &BuildRequest,
) {
    warn!(
        "Job {:?} requires features [{}] that no builder provides. Marking as \
         UnsatisfiableRequirements.",
        work.0.drv_path,
        work.0
            .required_system_features
            .as_deref()
            .unwrap_or_default()
    );
    let Some(sender) = recorder_sender.cloned() else {
        return;
    };
    let task = crate::scheduler::recorder::RecorderTask {
        derivation: std::sync::Arc::new(work.0.drv_path.clone()),
        result: crate::db::model::build_event::DrvBuildState::UnsatisfiableRequirements,
    };
    let drv_path = work.0.drv_path.clone();
    // Never wait on the recorder from the dispatch path.
    crate::services::spawn_logged("report-unsatisfiable-requirements", async move {
        if let Err(e) = sender.send(task).await {
            warn!(
                "Failed to report UnsatisfiableRequirements for {:?} to recorder: {:?}",
                drv_path, e
            );
        }
    });
}

async fn loop_builds(
    builders: HashMap<SystemName, Builder>,
    receiver: mpsc::Receiver<BuildRequest>,
    platform: Platform,
    metrics: Arc<BuildMetrics>,
    cancellation_token: CancellationToken,
) {
    let channels = start_builders(builders, &cancellation_token);
    let mut pending = Pending {
        receiver,
        buffer: VecDeque::new(),
        platform,
        metrics,
    };
    let mut permit_timer = tokio::time::interval(std::time::Duration::from_millis(10));
    let mut build_timer = tokio::time::interval(std::time::Duration::from_millis(100));

    while !cancellation_token.is_cancelled() {
        if !pending.drain() {
            warn!("System queue closing due to disconnected build queue");
            return;
        }
        let Some(front) = pending.buffer.front() else {
            build_timer.tick().await;
            continue;
        };
        let required = required_features(&front.0);
        let waited = wait_for_permit(
            &channels,
            &mut pending,
            &required,
            &mut permit_timer,
            &cancellation_token,
        )
        .await;
        let Some(permit) = waited else {
            return;
        };
        // Waiting only appends, so the front is still the job we matched.
        if let Some(work) = pending.buffer.pop_front() {
            permit.send(work);
        }
        pending.report();
    }

    info!("loop_builds service shutdown gracefully");
}

/// Start each builder's thread and keep its channel.
fn start_builders(
    builders: HashMap<SystemName, Builder>,
    cancellation_token: &CancellationToken,
) -> Vec<BuilderChannel> {
    builders
        .into_values()
        .map(|builder| BuilderChannel {
            builder_name: builder.builder_name.clone(),
            remote_uri: builder.remote_uri.clone(),
            supported_features: builder.supported_features.clone(),
            mandatory_features: builder.mandatory_features.clone(),
            circuit_breaker: builder.circuit_breaker.clone(),
            channel: builder.run(cancellation_token.clone()),
        })
        .collect()
}

fn required_features(drv: &crate::db::model::Drv) -> Vec<String> {
    drv.required_system_features
        .as_ref()
        .map(|s| s.split(',').map(|x| x.trim().to_string()).collect())
        .unwrap_or_default()
}

/// Builds received for a set of builders and not yet handed to one. The
/// channel is drained into the buffer so producers never see back pressure.
struct Pending {
    receiver: mpsc::Receiver<BuildRequest>,
    buffer: VecDeque<BuildRequest>,
    platform: Platform,
    metrics: Arc<BuildMetrics>,
}

impl Pending {
    fn push(&mut self, work: BuildRequest) {
        self.buffer.push_back(work);
        self.report();
    }

    /// Update the queued-builds metric.
    fn report(&self) {
        self.metrics
            .queued_builds
            .with_label_values(&[&self.platform])
            .set(self.buffer.len() as f64);
    }

    /// Buffer everything waiting on the channel. False once it closed.
    fn drain(&mut self) -> bool {
        loop {
            match self.receiver.try_recv() {
                Ok(work) => self.push(work),
                Err(mpsc::error::TryRecvError::Empty) => return true,
                Err(mpsc::error::TryRecvError::Disconnected) => return false,
            }
        }
    }
}

/// Wait for a usable builder able to take a job requiring `required`,
/// buffering new work meanwhile so a job that must wait (e.g. for a busy
/// `kvm` builder) never blocks the queue. `None` on shutdown.
async fn wait_for_permit<'a>(
    channels: &'a [BuilderChannel],
    pending: &mut Pending,
    required: &[String],
    permit_timer: &mut tokio::time::Interval,
    cancellation_token: &CancellationToken,
) -> Option<mpsc::Permit<'a, BuildRequest>> {
    let mut usable = usable_builders(channels, required).await;
    loop {
        if let Some(permit) = usable.iter().find_map(|bc| bc.channel.try_reserve().ok()) {
            return Some(permit);
        }
        tokio::select! {
            _ = cancellation_token.cancelled() => {
                info!("loop_builds service shutdown gracefully");
                return None;
            }
            _ = permit_timer.tick() => {
                // With no usable builder (all tripped), look again: one may
                // have recovered. The list used to be fixed for the job, so
                // it waited forever.
                if usable.is_empty() {
                    usable = usable_builders(channels, required).await;
                }
            }
            work = pending.receiver.recv() => match work {
                Some(work) => pending.push(work),
                None => {
                    warn!("System queue closing due to disconnected build queue");
                    return None;
                }
            },
        }
    }
}

/// A builder's channel, with what the dispatch loop needs to pick it.
struct BuilderChannel {
    builder_name: String,
    remote_uri: Option<String>,
    supported_features: Vec<String>,
    mandatory_features: Vec<String>,
    channel: mpsc::Sender<BuildRequest>,
    circuit_breaker: super::circuit_breaker::CircuitBreakerRegistry,
}

/// The builders that can build a job requiring `required_features` right
/// now: they offer the features and their circuit breaker is closed (a
/// tripped remote builder is probed once its cooldown has elapsed).
async fn usable_builders<'a>(
    build_channels: &'a [BuilderChannel],
    required_features: &[String],
) -> Vec<&'a BuilderChannel> {
    let mut compatible = Vec::new();
    for bc in build_channels {
        // Check mandatory features
        if !bc.mandatory_features.is_empty()
            && !required_features
                .iter()
                .any(|req| bc.mandatory_features.contains(req))
        {
            continue;
        }
        // Check if builder has all required features
        if !required_features
            .iter()
            .all(|req| bc.supported_features.contains(req))
        {
            continue;
        }
        if let Some(uri) = &bc.remote_uri {
            if !bc.circuit_breaker.is_available(&bc.builder_name).await
                && !bc.circuit_breaker.try_recover(&bc.builder_name, uri).await
            {
                continue;
            }
        }
        compatible.push(bc);
    }
    compatible
}

#[cfg(test)]
#[path = "system_queue_tests.rs"]
mod tests;
