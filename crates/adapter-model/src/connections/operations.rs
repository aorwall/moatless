//! The declared connections, as each of their two authorities reaches them.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use moatless_types::access_control::ScopeContext;
use moatless_types::adapter::{AdapterConnection, AdapterKind};
use moatless_types::store::StoreError;

use super::dao::{PgConnectionEventDao, StoredEvent};
use super::declared::DeclaredSet;
use super::ports::{ConnectionEvent, ConnectionInstaller, ConnectionLookup, ConnectionReader};
use crate::error::AdapterError;

/// Both connection handles over one declared set.
#[derive(Clone)]
pub struct ConnectionGraph {
    set: Arc<DeclaredSet>,
    events: Arc<PgConnectionEventDao>,
}

impl ConnectionGraph {
    pub(crate) fn over(set: DeclaredSet, events: PgConnectionEventDao) -> Self {
        Self {
            set: Arc::new(set),
            events: Arc::new(events),
        }
    }

    /// The connections a viewer administers.
    pub fn administration(&self) -> Arc<AdapterConnections> {
        Arc::new(AdapterConnections {
            set: self.set.clone(),
        })
    }

    /// The connections an Adapter routes against.
    pub fn routing(&self) -> Arc<ConnectionRouting> {
        Arc::new(ConnectionRouting {
            set: self.set.clone(),
            events: self.events.clone(),
        })
    }
}

/// Connections as a caller reaches them. Every declared connection is global,
/// so every viewer reads all of them.
pub struct AdapterConnections {
    set: Arc<DeclaredSet>,
}

#[expect(
    clippy::unused_async,
    reason = "the surface the stored connections had, which callers await"
)]
impl AdapterConnections {
    /// The connection with this id.
    pub async fn get(
        &self,
        _ctx: &ScopeContext,
        id: &str,
    ) -> Result<Option<AdapterConnection>, StoreError> {
        Ok(self.set.by_id(id))
    }

    /// The declared connections, in declaration order, for one Adapter or all.
    pub async fn list(
        &self,
        _ctx: &ScopeContext,
        kind: Option<AdapterKind>,
    ) -> Result<Vec<AdapterConnection>, StoreError> {
        Ok(self
            .set
            .all()
            .into_iter()
            .filter(|row| kind.is_none_or(|kind| row.adapter_kind == kind))
            .collect())
    }

    /// See [`super::resolve_connection`].
    pub async fn resolve(
        &self,
        ctx: &ScopeContext,
        kind: AdapterKind,
        connection_id: Option<&str>,
    ) -> Result<AdapterConnection, AdapterError> {
        super::resolve_connection(self, ctx, kind, connection_id).await
    }

    /// See [`super::connection_for_auth`].
    pub async fn for_auth(
        &self,
        ctx: &ScopeContext,
        id: &str,
    ) -> Result<AdapterConnection, AdapterError> {
        super::connection_for_auth(self, ctx, id).await
    }
}

#[async_trait]
impl ConnectionReader for AdapterConnections {
    async fn get(
        &self,
        ctx: &ScopeContext,
        id: &str,
    ) -> Result<Option<AdapterConnection>, StoreError> {
        AdapterConnections::get(self, ctx, id).await
    }

    async fn list(
        &self,
        ctx: &ScopeContext,
        kind: Option<AdapterKind>,
    ) -> Result<Vec<AdapterConnection>, StoreError> {
        AdapterConnections::list(self, ctx, kind).await
    }
}

/// Connections as an Adapter reaches them: the caller is the provider itself.
pub struct ConnectionRouting {
    set: Arc<DeclaredSet>,
    events: Arc<PgConnectionEventDao>,
}

#[expect(
    clippy::unused_async,
    reason = "the surface the stored connections had, which callers await"
)]
impl ConnectionRouting {
    /// See [`ConnectionLookup::by_scope_value`].
    pub async fn by_scope_value(
        &self,
        provider: &str,
        scope_value: &str,
    ) -> Result<Option<AdapterConnection>, StoreError> {
        Ok(self.set.by_account(provider, scope_value))
    }

    /// See [`ConnectionLookup::by_external_account`].
    pub async fn by_external_account(
        &self,
        provider: &str,
        external_account_id: &str,
    ) -> Result<Option<AdapterConnection>, StoreError> {
        Ok(self.set.by_account(provider, external_account_id))
    }

    /// See [`ConnectionLookup::by_id_trusted`].
    pub async fn by_id_trusted(&self, id: &str) -> Result<Option<AdapterConnection>, StoreError> {
        Ok(self.set.by_id(id))
    }

    /// See [`ConnectionLookup::by_provider`].
    pub async fn by_provider(&self, provider: &str) -> Result<Vec<AdapterConnection>, StoreError> {
        Ok(self
            .set
            .all()
            .into_iter()
            .filter(|row| row.adapter_kind.as_str() == provider)
            .collect())
    }

    /// See [`ConnectionLookup::record_event`].
    pub async fn record_event(
        &self,
        connection_id: &str,
        event_type: &str,
        subject_key: &str,
        external_id: &str,
    ) -> Result<(), StoreError> {
        self.events
            .record_event(connection_id, event_type, subject_key, external_id)
            .await
    }

    /// Every `event_type` a declared connection delivered at or after `since`;
    /// an event naming an undeclared id is dropped.
    pub async fn events_since(
        &self,
        event_type: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<ConnectionEvent>, StoreError> {
        let rows = self.set.all();
        Ok(self
            .events
            .events_since(event_type, since)
            .await?
            .into_iter()
            .filter_map(|mut event| {
                event.connection_id = self.set.key_of(&event.connection_id).to_string();
                connection_event(&rows, event)
            })
            .collect())
    }

    /// The `provider` connection whose webhook covers repositories of `owner`
    /// on `host`: the owner's own, else the host's
    /// [`INSTANCE_CONNECTION`](super::INSTANCE_CONNECTION).
    pub async fn for_repository(
        &self,
        provider: &str,
        host: &str,
        owner: &str,
    ) -> Result<Option<AdapterConnection>, StoreError> {
        if let Some(connection) = self.set.by_account(provider, owner) {
            return Ok(Some(connection));
        }
        Ok(self
            .set
            .by_account(provider, host)
            .filter(|connection| connection.connection_kind == super::INSTANCE_CONNECTION))
    }

    /// Rewrites connection id `previous` to `key` in the recorded events.
    pub async fn rename_events(&self, previous: &str, key: &str) -> Result<u64, StoreError> {
        self.events.rename(previous, key).await
    }

    /// Sets the user connection `key` acts as for a delivery with no
    /// Subscription, in place of `helm`.
    pub fn set_run_as(&self, key: &str, user_id: &str) {
        self.set.set_run_as(key, user_id);
    }

    /// See [`ConnectionInstaller::install`].
    pub async fn install(
        &self,
        connection: &AdapterConnection,
    ) -> Result<AdapterConnection, StoreError> {
        self.set.merge_transport(connection)
    }
}

/// `event` with its connection's Adapter and account. A github entry spans
/// several organizations under one id, so the account is the one owning the
/// event's `owner/name` subject, else the entry's first.
fn connection_event(rows: &[AdapterConnection], event: StoredEvent) -> Option<ConnectionEvent> {
    let owner = event.subject_key.split('/').next().unwrap_or_default();
    let mut matching = rows.iter().filter(|row| row.id == event.connection_id);
    let first = matching.clone().next()?;
    let row = matching
        .find(|row| row.scope_value.eq_ignore_ascii_case(owner))
        .unwrap_or(first);
    Some(ConnectionEvent {
        connection_id: event.connection_id,
        adapter_kind: row.adapter_kind.as_str().to_string(),
        scope_value: row.scope_value.clone(),
        subject_key: event.subject_key,
        external_id: event.external_id,
        received_at: event.received_at,
    })
}

#[async_trait]
impl ConnectionLookup for ConnectionRouting {
    async fn by_scope_value(
        &self,
        provider: &str,
        scope_value: &str,
    ) -> Result<Option<AdapterConnection>, StoreError> {
        ConnectionRouting::by_scope_value(self, provider, scope_value).await
    }

    async fn by_external_account(
        &self,
        provider: &str,
        external_account_id: &str,
    ) -> Result<Option<AdapterConnection>, StoreError> {
        ConnectionRouting::by_external_account(self, provider, external_account_id).await
    }

    async fn by_id_trusted(&self, id: &str) -> Result<Option<AdapterConnection>, StoreError> {
        ConnectionRouting::by_id_trusted(self, id).await
    }

    async fn by_provider(&self, provider: &str) -> Result<Vec<AdapterConnection>, StoreError> {
        ConnectionRouting::by_provider(self, provider).await
    }

    async fn record_event(
        &self,
        connection_id: &str,
        event_type: &str,
        subject_key: &str,
        external_id: &str,
    ) -> Result<(), StoreError> {
        ConnectionRouting::record_event(self, connection_id, event_type, subject_key, external_id)
            .await
    }
}

#[async_trait]
impl ConnectionInstaller for ConnectionRouting {
    async fn install(
        &self,
        connection: &AdapterConnection,
    ) -> Result<AdapterConnection, StoreError> {
        ConnectionRouting::install(self, connection).await
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use moatless_types::adapter::{AdapterConnection, AdapterKind};

    use super::connection_event;
    use crate::connections::dao::StoredEvent;

    fn org(account: &str) -> AdapterConnection {
        let now = Utc::now();
        AdapterConnection {
            id: "github".into(),
            adapter_kind: AdapterKind::Github,
            connection_kind: "org_webhook".into(),
            scope_value: account.into(),
            credential_ref: None,
            webhook_secret: None,
            transport_config: serde_json::json!({}),
            created_by: "helm".into(),
            scope: moatless_types::access_control::Scope::Global,
            owner_user_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn event(connection_id: &str, subject_key: &str) -> StoredEvent {
        StoredEvent {
            connection_id: connection_id.into(),
            subject_key: subject_key.into(),
            external_id: "sha".into(),
            received_at: Utc::now(),
        }
    }

    #[test]
    fn an_event_reads_the_organization_its_repository_belongs_to() {
        let rows = [org("acme"), org("widgets")];
        let read = connection_event(&rows, event("github", "Widgets/api")).expect("declared");
        assert_eq!(read.scope_value, "widgets");
    }

    #[test]
    fn an_event_under_an_undeclared_id_reads_as_gone() {
        assert!(connection_event(&[org("acme")], event("conn_old", "acme/api")).is_none());
    }
}
