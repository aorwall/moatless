//! What a provider crate names to reach an Adapter connection, and the policy
//! every consumer of one shares.
//!
//! A provider compiles no database driver, so it names no handle in
//! [`crate::connections`] directly — see [`ConnectionLookup`],
//! [`ConnectionReader`], and [`ConnectionInstaller`]. Implemented under
//! `postgres`, and for tests by `crate::test_support::InMemoryConnections`.

use async_trait::async_trait;
use tracing::{debug, warn};

use crate::error::{AdapterError, SharedAdapterError};
use crate::loops::LoopReader;
use crate::metrics::{inbound_reason, record_inbound};
use chrono::{DateTime, Utc};
use moatless_types::access_control::ScopeContext;
use moatless_types::adapter::{AdapterConnection, AdapterKind};
use moatless_types::loops::SubscriptionMatch;
use moatless_types::store::StoreError;

/// The `connection_kind` of a connection keyed by an instance's host, whose
/// webhook covers every owner on it.
pub const INSTANCE_CONNECTION: &str = "instance";

/// The `event_type` a default-branch push is recorded under, per repository,
/// with the pushed sha.
pub const DEFAULT_BRANCH_PUSH: &str = "push";

/// The `event_type` a repository created, renamed, transferred, deleted or
/// otherwise changed is recorded under, per repository, with the action.
pub const REPOSITORY_CHANGE: &str = "repository";

/// One event a connection's webhook delivered, as
/// [`ConnectionLookup::record_event`] last recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionEvent {
    pub connection_id: String,
    /// The delivering connection's Adapter, named as its provider is.
    pub adapter_kind: String,
    /// The delivering connection's scope value: a GitHub owner, or an
    /// instance's host.
    pub scope_value: String,
    /// `owner/repo`.
    pub subject_key: String,
    pub external_id: String,
    pub received_at: DateTime<Utc>,
}

/// The connection reads a provider makes as itself, where there is no viewer to
/// filter by: an inbound event names its tenant, and a stored Binding names the
/// connection it was created against.
#[async_trait]
pub trait ConnectionLookup: Send + Sync {
    /// The Adapter's connection for this scope value, or `None`.
    async fn by_scope_value(
        &self,
        provider: &str,
        scope_value: &str,
    ) -> Result<Option<AdapterConnection>, StoreError>;

    /// The Adapter's connection for this external account, or `None`.
    async fn by_external_account(
        &self,
        provider: &str,
        external_account_id: &str,
    ) -> Result<Option<AdapterConnection>, StoreError>;

    /// The connection with this id, whoever owns it. For a caller that must be
    /// held to what it may see, take [`ConnectionReader::get`] instead.
    async fn by_id_trusted(&self, id: &str) -> Result<Option<AdapterConnection>, StoreError>;

    /// Every connection installed for this Adapter, oldest first.
    async fn by_provider(&self, provider: &str) -> Result<Vec<AdapterConnection>, StoreError>;

    /// Record that `connection_id`'s webhook delivered `event_type` for
    /// `subject_key`, reporting `external_id`. Call it only for a delivery whose
    /// signature verified: the record is evidence of what the hook sends.
    async fn record_event(
        &self,
        connection_id: &str,
        event_type: &str,
        subject_key: &str,
        external_id: &str,
    ) -> Result<(), StoreError>;
}

/// The connection reads a provider makes on behalf of a caller. Both are
/// filtered by what `ctx` may see.
#[async_trait]
pub trait ConnectionReader: Send + Sync {
    /// The connection with this id, when `ctx` may see it.
    async fn get(
        &self,
        ctx: &ScopeContext,
        id: &str,
    ) -> Result<Option<AdapterConnection>, StoreError>;

    /// The connections `ctx` may see, oldest first, for one Adapter or all.
    async fn list(
        &self,
        ctx: &ScopeContext,
        kind: Option<AdapterKind>,
    ) -> Result<Vec<AdapterConnection>, StoreError>;
}

/// The connection an OAuth install writes for the account it just granted, over
/// the lookup that carries the existing row's ownership forward.
#[async_trait]
pub trait ConnectionInstaller: ConnectionLookup {
    /// Write the connection, keyed by its Adapter and external account.
    async fn install(
        &self,
        connection: &AdapterConnection,
    ) -> Result<AdapterConnection, StoreError>;
}

/// The connection `id` names, as an error when the caller may not see it.
pub async fn connection_for_auth(
    connections: &dyn ConnectionReader,
    ctx: &ScopeContext,
    id: &str,
) -> Result<AdapterConnection, AdapterError> {
    connections.get(ctx, id).await?.ok_or_else(|| {
        SharedAdapterError::NotFound(format!("Provider connection {id} not found")).into()
    })
}

/// The connection a caller's request runs against: the one it named, or the
/// single one of that Adapter it can see. Every error here is a CLI hint, so
/// each names what to pass next.
pub async fn resolve_connection(
    connections: &dyn ConnectionReader,
    ctx: &ScopeContext,
    kind: AdapterKind,
    connection_id: Option<&str>,
) -> Result<AdapterConnection, AdapterError> {
    if let Some(id) = connection_id {
        let conn = connection_for_auth(connections, ctx, id).await?;
        if conn.adapter_kind != kind {
            return Err(SharedAdapterError::BadRequest(format!(
                "Connection {id} is for adapter {}, not {}",
                conn.adapter_kind,
                kind.as_str()
            ))
            .into());
        }
        return Ok(conn);
    }
    let rows = connections.list(ctx, Some(kind)).await?;
    let mut iter = rows.into_iter();
    match (iter.next(), iter.next()) {
        (None, _) => Err(SharedAdapterError::BadRequest(format!(
            "No {} connection configured. Create one with `moat adapters connections create --adapter {} ...` first.",
            kind.as_str(),
            kind.as_str()
        )).into()),
        (Some(only), None) => Ok(only),
        (Some(first), Some(second)) => {
            let mut ids: Vec<String> = vec![first.id, second.id];
            for row in iter {
                ids.push(row.id);
            }
            Err(SharedAdapterError::BadRequest(format!(
                "Multiple {} connections accessible: [{}]. Pass --connection <id> to choose.",
                kind.as_str(),
                ids.join(", ")
            )).into())
        }
    }
}

/// Resolve one inbound chat event to its connection and Subscription, the
/// tenant-isolation check every chat Adapter must apply identically.
///
/// `Ok(None)` is already metered: each early return records its own
/// `inbound_reason`, so a caller that drops the `None` still gets an
/// operator-queryable reason.
pub async fn resolve_chat_provider_event(
    connections: &dyn ConnectionLookup,
    loops: &dyn LoopReader,
    provider: &str,
    scope_value: &str,
    source_id: &str,
) -> Result<Option<(AdapterConnection, SubscriptionMatch)>, AdapterError> {
    // Look up exactly the requested scope_value. We deliberately do not fall
    // back to the "default" connection when scope_value is unknown — that would
    // silently route a tenant A event to tenant B's connection. Callers that
    // want the default behavior pass "default" explicitly.
    let Some(connection) = connections.by_scope_value(provider, scope_value).await? else {
        warn!(
            provider,
            scope_value, "No provider connection matched incoming event"
        );
        record_inbound(provider, "ignored", inbound_reason::NO_CONNECTION, "", "");
        return Ok(None);
    };

    let subscription = loops
        .subscription_for_source(provider, source_id)
        .await?
        .or(loops.wildcard_subscription(provider).await?);
    let Some(subscription) = subscription else {
        record_inbound(
            provider,
            "ignored",
            inbound_reason::NO_RULE_MATCH,
            "",
            &connection.id,
        );
        return Ok(None);
    };

    if subscription.connection_id != connection.id {
        debug!(
            provider,
            source_id,
            subscription_id = %subscription.id,
            connection_id = %connection.id,
            "Task trigger belongs to a different connection"
        );
        record_inbound(
            provider,
            "ignored",
            inbound_reason::WRONG_CONNECTION,
            &subscription.id,
            &connection.id,
        );
        return Ok(None);
    }

    Ok(Some((connection, subscription)))
}
