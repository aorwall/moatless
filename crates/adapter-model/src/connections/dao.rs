//! The tables that name a connection id, and nothing that decides over them.
//!
//! Private to the crate: a caller outside it takes one of the two handles in
//! [`crate::connections`], which carry the authority each operation runs under.

mod postgres;

pub(crate) use postgres::{PgConnectionEventDao, StoredEvent};
