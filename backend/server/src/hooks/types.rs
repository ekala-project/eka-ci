use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

/// Configuration for a post-build hook
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PostBuildHook {
    /// Name of the hook (used for logging and identification)
    pub name: String,

    /// Command and arguments to execute
    /// Environment variables can be referenced with shell syntax (e.g., "$OUT_PATHS")
    pub command: Vec<String>,

    /// Additional environment variables to set
    #[serde(default)]
    pub env: HashMap<String, String>,
}

/// Task sent to the HookExecutor service
#[derive(Debug, Serialize, Deserialize)]
pub struct HookTask {
    /// Path to the derivation that was built
    pub drv_path: String,

    /// Output store paths from the build
    pub out_paths: Vec<String>,

    /// Hooks to execute (regular + FOD-specific if applicable)
    pub hooks: Vec<PostBuildHook>,

    /// Additional context about the build
    pub context: HookContext,

    /// Optional channel to send hook results back.
    /// Skipped during serialization — on replay the results are not
    /// forwarded, but the hooks themselves are re-executed.
    #[serde(skip)]
    pub result_sender: Option<mpsc::Sender<HookResult>>,
}

/// Context information provided to hooks
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookContext {
    /// Name of the job from config
    pub job_name: String,

    /// Whether this is a fixed-output derivation
    pub is_fod: bool,

    /// Build system (e.g., "x86_64-linux")
    pub system: String,

    /// Package name (if available)
    pub pname: Option<String>,

    /// Absolute path to the drv's build log (`{logs_dir}/{drv_hash}/build.log`),
    /// or `None` if no log file exists. Exported to hooks as
    /// `EKA_BUILD_LOG_PATH`; the variable is left unset when this is `None`.
    #[serde(default)]
    pub build_log_path: Option<String>,

    /// Git commit SHA being built
    pub commit_sha: String,
}

/// Result of executing a hook
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookResult {
    /// Name of the hook that was executed
    pub hook_name: String,

    /// Exit code from the hook command
    pub exit_code: Option<i32>,

    /// Whether the hook execution succeeded
    pub success: bool,

    /// Path to the hook's log file
    pub log_path: String,

    /// Path to the derivation
    pub drv_path: String,

    /// When the hook started executing
    pub started_at: chrono::DateTime<chrono::Utc>,

    /// When the hook completed
    pub completed_at: chrono::DateTime<chrono::Utc>,
}
