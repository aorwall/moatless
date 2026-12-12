//! Actions: named, typed operations defined in Helm's `actions`.
//!
//! A Task's agent requests one, a person in its approver group approves, and
//! the backend runs it as the Action's invoker role. Nothing an executor needs
//! reaches the Sandbox.

pub mod catalog;
pub(crate) mod dao;
pub mod error;
pub mod events;
pub mod handlers;
pub mod ports;
pub mod routes;
pub mod schemas;
pub mod service;
pub mod spec;
