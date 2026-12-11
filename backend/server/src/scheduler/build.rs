mod builder;
mod builder_thread;
pub mod circuit_breaker;
mod queue;
mod system_queue;

pub use builder::*;
pub use circuit_breaker::CircuitBreakerRegistry;
pub use queue::*;
pub use system_queue::*;

pub type Platform = String;

/// Snapshot of available builders' platforms and feature sets, shared with
/// the ingress service so it can detect drvs no builder can build early
/// (before the drv reaches the build queue, which could only drop it and
/// leave it `Buildable` forever).
#[derive(Clone, Debug)]
pub struct BuilderFeatureSnapshot {
    builders: Vec<BuilderCapabilities>,
}

/// What one builder can build.
#[derive(Clone, Debug)]
pub struct BuilderCapabilities {
    pub platform: Platform,
    pub supported_features: Vec<String>,
    pub mandatory_features: Vec<String>,
}

impl BuilderFeatureSnapshot {
    pub fn new(builders: Vec<BuilderCapabilities>) -> Self {
        Self { builders }
    }

    /// Check if at least one builder can build a drv for `system` with the
    /// given required system features. `builtin` drvs run on the default
    /// platform, which always has a local builder.
    pub fn can_build(&self, system: &str, required_features: &Option<String>) -> bool {
        let required: Vec<String> = required_features
            .as_ref()
            .map(|s| s.split(',').map(|x| x.trim().to_string()).collect())
            .unwrap_or_default();

        self.builders.iter().any(|builder| {
            if system != "builtin" && builder.platform != system {
                return false;
            }
            // If builder has mandatory features, drv must require at least one
            let mandatory = &builder.mandatory_features;
            if !mandatory.is_empty() && !required.iter().any(|req| mandatory.contains(req)) {
                return false;
            }
            required
                .iter()
                .all(|req| builder.supported_features.contains(req))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builder(platform: &str, supported: &[&str], mandatory: &[&str]) -> BuilderCapabilities {
        BuilderCapabilities {
            platform: platform.to_string(),
            supported_features: supported.iter().map(|s| s.to_string()).collect(),
            mandatory_features: mandatory.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn a_drv_for_a_platform_without_builders_cannot_be_built() {
        let snapshot = BuilderFeatureSnapshot::new(vec![builder("x86_64-linux", &[], &[])]);
        assert!(snapshot.can_build("x86_64-linux", &None));
        assert!(snapshot.can_build("builtin", &None));
        assert!(!snapshot.can_build("aarch64-linux", &None));
    }

    #[test]
    fn features_must_be_supported_and_mandatory_ones_requested() {
        let snapshot = BuilderFeatureSnapshot::new(vec![
            builder("x86_64-linux", &["kvm"], &[]),
            builder("x86_64-linux", &["big-parallel"], &["big-parallel"]),
        ]);
        assert!(snapshot.can_build("x86_64-linux", &Some("kvm".into())));
        assert!(snapshot.can_build("x86_64-linux", &Some("big-parallel".into())));
        assert!(!snapshot.can_build("x86_64-linux", &Some("kvm, big-parallel".into())));
        assert!(!snapshot.can_build("x86_64-linux", &Some("nixos-test".into())));
    }
}
