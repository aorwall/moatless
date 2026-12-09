//! The `secret_audit_events` trail: who reached for which credential, and how
//! it went.

use std::sync::Arc;

use async_trait::async_trait;

use super::models::SecretRecord;

pub(crate) struct SecretAuditInput<'a> {
    pub secret_id: Option<&'a str>,
    pub actor_id: &'a str,
    pub action: &'a str,
    pub scope_type: &'a str,
    pub scope_id: Option<&'a str>,
    pub key: &'a str,
    pub result: &'a str,
}

#[async_trait]
pub(crate) trait SecretAuditDao: Send + Sync {
    async fn record(&self, input: SecretAuditInput<'_>) -> Result<(), sqlx::Error>;
}

/// The one way to append to `secret_audit_events`.
pub struct SecretAudit {
    events: Arc<dyn SecretAuditDao>,
}

impl SecretAudit {
    pub(crate) fn new(events: Arc<dyn SecretAuditDao>) -> Self {
        Self { events }
    }

    /// Record a reach for a stored secret. Fail-closed: the caller propagates
    /// the error, so an unrecordable read does not return a value.
    pub(crate) async fn record_secret(
        &self,
        secret_id: Option<&str>,
        actor_id: &str,
        action: &str,
        record: &SecretRecord,
        result: &str,
    ) -> Result<(), sqlx::Error> {
        self.record_secret_key(
            secret_id,
            actor_id,
            action,
            &record.scope,
            record.owner_user_id.as_deref(),
            &record.key,
            result,
        )
        .await
    }

    /// [`Self::record_secret`] for a key that may have no record yet, such as
    /// a refused create.
    #[expect(clippy::too_many_arguments, reason = "one argument per audit column")]
    pub(crate) async fn record_secret_key(
        &self,
        secret_id: Option<&str>,
        actor_id: &str,
        action: &str,
        scope: &str,
        owner_user_id: Option<&str>,
        key: &str,
        result: &str,
    ) -> Result<(), sqlx::Error> {
        // `secrets.scope` goes in `scope_type` and `secrets.owner_user_id` in
        // `scope_id`, which is the shape the table was written with.
        self.events
            .record(SecretAuditInput {
                secret_id,
                actor_id,
                action,
                scope_type: scope,
                scope_id: owner_user_id,
                key,
                result,
            })
            .await
    }
}
