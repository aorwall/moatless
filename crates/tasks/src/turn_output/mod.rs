//! The result a Turn returns as data: the JSON Schema it was asked with, and
//! the value checked against it.

pub(crate) mod dao;
pub mod error;
mod explain_cost;
pub mod handlers;
pub mod routes;
pub mod schema;
pub mod schemas;
pub mod service;
