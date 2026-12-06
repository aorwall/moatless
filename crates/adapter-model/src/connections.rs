//! Adapter connections: which external account an Adapter speaks for, as
//! Helm's `connections` declares them.
//!
//! Two authorities run over the same set and stay apart:
//! [`AdapterConnections`] runs every operation under a viewer's
//! `ScopeContext`; [`ConnectionRouting`] runs unscoped, where an inbound
//! event, not a session, decides the tenant.
//!
//! Both are built by [`crate::compose::adapter_connections`]; providers name a
//! capability trait from [`ports`] instead of linking a database driver.

#[cfg(feature = "postgres")]
pub(crate) mod dao;
#[cfg(feature = "postgres")]
pub(crate) mod declared;
#[cfg(feature = "postgres")]
mod operations;
mod ports;

#[cfg(feature = "postgres")]
pub use operations::{AdapterConnections, ConnectionGraph, ConnectionRouting};
pub use ports::{
    ConnectionEvent, ConnectionInstaller, ConnectionLookup, ConnectionReader, DEFAULT_BRANCH_PUSH,
    INSTANCE_CONNECTION, REPOSITORY_CHANGE, connection_for_auth, resolve_chat_provider_event,
    resolve_connection,
};

#[cfg(test)]
mod tests;
