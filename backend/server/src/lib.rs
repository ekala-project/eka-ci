//! EkaCI Server Library
//!
//! This library crate exposes the server modules for testing.

pub mod ai;
pub mod auth;
pub mod auto_merge;
pub mod cache_permissions;
// Re-export the change_summary crate to maintain backward compatibility with existing imports
pub use change_summary;
// Compatibility layer for legacy change_summary functions
pub mod change_summary_compat;
pub mod channels;
pub mod checks;
pub mod ci;
pub mod client;
pub mod config;
pub mod db;
pub mod dependency_comparison;
pub mod forge;
pub mod git;
pub mod gitea;
pub mod github;
pub mod github_permissions;
pub mod gitlab;
pub mod grpc;
// Re-export the graph crate to maintain backward compatibility with existing imports
pub use graph;
pub mod graph_compat;
pub mod hooks;
// Re-export JobsetData from shared for backward compatibility
pub use shared::types::JobsetData;
pub mod mcp;
pub mod metrics;
pub mod nix;
pub mod path_safety;
pub mod scheduler;
pub mod search_index;
pub mod secret;
pub mod services;
pub mod skills;
pub mod web;
pub mod webhook_security;
