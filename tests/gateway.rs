//! Consolidated end-to-end HTTP integration suite for Octoroute v3/v4 contracts.
//!
//! Compiling the gateway suites into one integration binary cuts redundant
//! linker invocations on every mutation build while preserving all scenarios.

mod gateway_suite;
