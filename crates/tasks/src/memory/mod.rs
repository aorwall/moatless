//! Memory: what agents keep for later Tasks, stored outside the sandbox.
//!
//! A request is made for a Task, which supplies every scope id, so a caller
//! never names another Workspace's or Loop's memory. Each request reaches one
//! scope: the one it names, else the Task's Loop, else the Task. The
//! exceptions are the admin routes under `/api/v1/admin/memory`, which list
//! and delete in every scope.

pub(crate) mod dao;
pub mod error;
pub mod handlers;
pub mod models;
pub mod operations;
pub mod preload;
pub mod routes;
pub mod schemas;
pub mod service;
pub mod sweep;
