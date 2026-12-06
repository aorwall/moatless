//! Owner construction for the declared connections.

use moatless_core::declared_connections::DeclaredConnections;
use sqlx::PgPool;

use crate::connections::ConnectionGraph;
use crate::connections::dao::PgConnectionEventDao;
use crate::connections::declared::DeclaredSet;

/// Build both connection handles over `declared` and the shared pool.
pub fn adapter_connections(pool: PgPool, declared: &DeclaredConnections) -> ConnectionGraph {
    ConnectionGraph::over(
        DeclaredSet::from_config(declared),
        PgConnectionEventDao::new(pool),
    )
}
