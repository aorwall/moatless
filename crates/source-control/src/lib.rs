//! The registry that hands out source control driver instances, and the REST
//! plumbing the driver crates share. T3 Code calls this layer
//! `source-control-core`.
//!
//! Nothing here names a provider kind: each driver crate supplies a
//! [`moatless_ports::source_control::DriverFactory`], and `server::compose`
//! registers them.

#![cfg_attr(test, expect(clippy::unwrap_used, reason = "tests fail by panicking"))]

mod credit;
pub mod pulls;
mod registry;
pub mod rest;
pub mod webhook;

pub use credit::credit_driver;
pub use registry::SourceControlDrivers;
