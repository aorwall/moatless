//! Workspace domain module.
//!
//! A Workspace owns the run-configuration and places 0..n repositories. A
//! Repository is a reusable git pointer; a Task references a Workspace. Every
//! Workspace comes from the deployment's Helm values, through [`catalog`].

pub mod catalog;
pub mod credentials;
pub(crate) mod dao;
pub mod error;
pub mod git_sync;
pub(crate) mod handlers;
pub mod models;
pub mod operations;
pub mod provision;
pub mod routes;
pub mod schemas;
pub mod scripts;

pub use operations::Workspaces;
