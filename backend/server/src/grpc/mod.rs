//! Experimental gRPC builder protocol (`[grpc]` in `ekaci.toml`).
//!
//! Builders self-register with `Join` and keep an `OpenTunnel` stream
//! open. Registration only: no builds are dispatched over gRPC yet.

// Handlers must return `tonic::Status`; boxing it would only add
// conversions at every call site.
#![allow(clippy::result_large_err)]

mod registry;
mod server;
mod service;

pub use registry::{BuilderInfo, BuilderRegistry};
pub use server::{serve, start};
pub use service::{BuilderGrpcService, SESSION_METADATA_KEY};

#[cfg(test)]
mod tests;
