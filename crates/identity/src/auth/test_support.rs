//! Provider-token DAO stub for unit tests.
//!
//! `ProviderTokenDao` has no `automock` (mockall can't synthesise the
//! `Option<&str>` / `Option<&Value>` lifetimes in its async-trait methods), so
//! tests use this hand-written stub.

use async_trait::async_trait;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::codex_blob::{CodexBlobOutcome, CodexBlobRefresher};
use super::models::{GithubTokenPresence, ProviderAccessToken, ProviderToken};
use super::provider_token_dao::ProviderTokenDao;
use moatless_types::agent::CodexScope;

/// Canned `provider_tokens` rows at each scope. Writes are accepted and
/// dropped. Reads honour the same `user > global` precedence as
/// `PgProviderTokenDao`.
#[derive(Default)]
pub struct StubProviderTokens {
    /// Canned user-scope row, optionally restricted to [`Self::user_id`].
    pub user_row: Option<ProviderToken>,
    /// When set, the canned user row exists only at this exact user scope.
    pub user_id: Option<String>,
    /// The singleton global github row. An org-wide row no lookup consults. Set
    /// it to assert that a caller reaches nothing when they hold no row of
    /// their own.
    pub global_row: Option<ProviderToken>,
    /// Rows for further users, each found only at its own user scope and
    /// ahead of [`Self::user_row`].
    pub other_rows: Vec<(String, ProviderToken)>,
    /// Number of persistence mutations attempted through this stub.
    pub writes: AtomicUsize,
    /// The last row [`ProviderTokenDao::upsert_token_with_auth_method`] was
    /// asked to write, so a test can assert on the credential a caller
    /// installed rather than only that it wrote something.
    pub last_auth_method_upsert: Mutex<Option<UpsertedToken>>,
    /// What [`ProviderTokenDao::find_provider_token_full`] answers from its
    /// second call on, standing in for a row another caller rewrote.
    pub reread_row: Option<ProviderToken>,
    full_reads: AtomicUsize,
}

/// What one [`ProviderTokenDao::upsert_token_with_auth_method`] call carried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertedToken {
    pub auth_method: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub token_type: Option<String>,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl StubProviderTokens {
    /// One canned user-level row for every provider lookup.
    pub fn with_user_row(row: Option<ProviderToken>) -> Self {
        Self {
            user_row: row,
            ..Self::default()
        }
    }

    /// One canned user-level row at an exact user scope.
    pub fn with_user_row_for(user_id: &str, row: ProviderToken) -> Self {
        Self {
            user_row: Some(row),
            user_id: Some(user_id.to_string()),
            ..Self::default()
        }
    }

    /// Add a row that exists only at `user_id`'s scope.
    pub fn with_row_for(mut self, user_id: &str, row: ProviderToken) -> Self {
        self.other_rows.push((user_id.to_string(), row));
        self
    }

    pub fn with_global_row(mut self, row: ProviderToken) -> Self {
        self.global_row = Some(row);
        self
    }

    fn user_row(&self, user_id: &str) -> Option<&ProviderToken> {
        if let Some((_, row)) = self.other_rows.iter().find(|(id, _)| id == user_id) {
            return Some(row);
        }
        self.user_row
            .as_ref()
            .filter(|_| self.user_id.as_deref().is_none_or(|id| id == user_id))
    }

    fn github_user_row(&self, user_id: &str) -> Option<&ProviderToken> {
        self.user_row(user_id).filter(|r| r.provider == "github")
    }
}

/// Build a GitHub `provider_tokens` row with the given `auth_method` and
/// `access_token`.
pub fn github_row(auth_method: &str, access_token: &str) -> ProviderToken {
    ProviderToken {
        user_id: "u1".to_string(),
        provider: "github".to_string(),
        access_token: access_token.to_string(),
        refresh_token: None,
        token_type: Some("pat".to_string()),
        auth_method: Some(auth_method.to_string()),
        expires_at: None,
        metadata: None,
        created_at: None,
        updated_at: None,
        provider_user_id: None,
        provider_login: None,
    }
}

fn presence(row: &ProviderToken) -> GithubTokenPresence {
    GithubTokenPresence {
        auth_method: row.auth_method.clone(),
        login: row
            .metadata
            .as_ref()
            .and_then(|m| m.get("login"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        refresh_failure: row
            .metadata
            .as_ref()
            .is_some_and(|m| m.get("refresh_failure").is_some()),
    }
}

#[async_trait]
impl ProviderTokenDao for StubProviderTokens {
    async fn find_user_by_provider_login(
        &self,
        _provider: &str,
        _provider_login: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        Ok(None)
    }

    async fn healthy_codex_scopes(&self) -> Result<Vec<CodexScope>, sqlx::Error> {
        Ok(Vec::new())
    }

    async fn find_user_by_provider_account(
        &self,
        _provider: &str,
        _provider_user_id: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        Ok(None)
    }

    async fn find_app_token(&self, _provider: &str) -> Result<Option<ProviderToken>, sqlx::Error> {
        Ok(None)
    }

    async fn upsert_app_token(
        &self,
        _provider: &str,
        _access_token: &str,
        _refresh_token: Option<&str>,
        _token_type: Option<&str>,
        _metadata: Option<&serde_json::Value>,
        _expires_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<(), sqlx::Error> {
        Ok(())
    }

    async fn refresh_codex_blob(
        &self,
        _scope: &CodexScope,
        _refresher: &(dyn CodexBlobRefresher + '_),
    ) -> Result<Option<CodexBlobOutcome>, sqlx::Error> {
        Ok(None)
    }

    async fn find_provider_token(
        &self,
        user_id: &str,
        provider: &str,
    ) -> Result<Option<ProviderAccessToken>, sqlx::Error> {
        Ok(self
            .user_row(user_id)
            .filter(|r| r.provider == provider)
            .map(|r| ProviderAccessToken {
                access_token: r.access_token.clone(),
            }))
    }

    async fn find_provider_token_full(
        &self,
        user_id: &str,
        provider: &str,
    ) -> Result<Option<ProviderToken>, sqlx::Error> {
        let row = match &self.reread_row {
            Some(reread) if self.full_reads.fetch_add(1, Ordering::SeqCst) > 0 => Some(reread),
            _ => self.user_row(user_id),
        };
        Ok(row.filter(|r| r.provider == provider).cloned())
    }

    async fn upsert_token(
        &self,
        _user_id: &str,
        _provider: &str,
        _access_token: &str,
        _refresh_token: Option<&str>,
        _token_type: Option<&str>,
        _metadata: Option<&serde_json::Value>,
    ) -> Result<(), sqlx::Error> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn upsert_token_with_auth_method(
        &self,
        _user_id: &str,
        _provider: &str,
        auth_method: &str,
        access_token: &str,
        refresh_token: Option<&str>,
        token_type: Option<&str>,
        _metadata: Option<&serde_json::Value>,
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<(), sqlx::Error> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut recorded) = self.last_auth_method_upsert.lock() {
            *recorded = Some(UpsertedToken {
                auth_method: auth_method.to_string(),
                access_token: access_token.to_string(),
                refresh_token: refresh_token.map(str::to_string),
                token_type: token_type.map(str::to_string),
                expires_at,
            });
        }
        Ok(())
    }

    async fn find_user_providers_with_prefix(
        &self,
        user_id: &str,
        prefix: &str,
    ) -> Result<Vec<String>, sqlx::Error> {
        Ok(self
            .user_row(user_id)
            .filter(|r| r.provider.starts_with(prefix))
            .map_or_default(|r| vec![r.provider.clone()]))
    }

    async fn link_provider_account(
        &self,
        _user_id: &str,
        _provider: &str,
        _provider_user_id: &str,
        _provider_login: &str,
    ) -> Result<(), sqlx::Error> {
        Ok(())
    }

    async fn delete_token(&self, _user_id: &str, _provider: &str) -> Result<(), sqlx::Error> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn find_codex_blob(
        &self,
        _scope: &CodexScope,
    ) -> Result<Option<ProviderToken>, sqlx::Error> {
        Ok(None)
    }

    async fn upsert_codex_blob(
        &self,
        _scope: &CodexScope,
        _access_token: &str,
        _refresh_token: Option<&str>,
        _token_type: Option<&str>,
        _metadata: Option<&serde_json::Value>,
    ) -> Result<(), sqlx::Error> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn delete_codex_blob(&self, _scope: &CodexScope) -> Result<(), sqlx::Error> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn find_github_row(&self, user_id: &str) -> Result<Option<ProviderToken>, sqlx::Error> {
        Ok(self.github_user_row(user_id).cloned())
    }

    async fn find_github_scope_presence(
        &self,
        user_id: &str,
    ) -> Result<Option<GithubTokenPresence>, sqlx::Error> {
        Ok(self.github_user_row(user_id).map(presence))
    }
}
