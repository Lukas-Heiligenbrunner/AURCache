//! Shapes and helpers shared across the workspace: the API types the server,
//! CLI and browser frontend all speak, plus the small pieces of behaviour that
//! would otherwise be duplicated or force a heavyweight dependency.
//!
//! Everything here is either dependency-free or behind a feature, so a wasm
//! consumer can take `default-features = false` and still get the types.

pub mod api;
pub mod artifact;
/// Requires the `beneath` feature.
#[cfg(feature = "beneath")]
pub mod beneath;
pub mod build_deps;
pub mod build_flags;
pub mod build_state;
/// SHA-256 as lowercase hex. Requires the `digest` feature.
#[cfg(feature = "digest")]
pub mod digest;
pub mod docs;
/// The warning for an environment variable whose value does not parse.
pub mod env_warning;
/// Filesystem helpers. Requires the `fs` feature: `std::fs` is meaningless in
/// a browser, so wasm consumers leave it off.
#[cfg(feature = "fs")]
pub mod fs;
pub mod parallelism;
pub mod ports;
pub mod repo;
pub mod schedule;
pub mod server_env;
pub mod settings;
pub mod shell;
pub mod source;
pub mod ssh_key;
/// Sizes and durations as configuration writes them (`40G`, `3h`).
pub mod units;
/// What an upload of packages built elsewhere may carry, by name.
pub mod upload;
/// The version string binaries report: their crate release, plus the commit
/// when the build is not exactly that release.
pub mod version;
pub mod worker;
/// What a worker declares it can be configured with, and what it is running.
pub mod worker_config;
