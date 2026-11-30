//! Octoroute v4 session-, capacity-, and quota-aware inference fabric.
//!
//! Virtual routes select among heterogeneous local pools, isolated cloud
//! providers, and tracked native-CLI lanes while preserving strict local-only
//! privacy, pinned sessions, quota caps, and pre-commit fallback.

pub mod cli;
pub mod client;
pub mod gateway;
pub mod telemetry;
