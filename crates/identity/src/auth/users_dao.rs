//! User table queries.

use super::users::{USER_COLUMNS, User};
use async_trait::async_trait;
use moatless_core::db::DbPool;
use sqlx::AssertSqlSafe;

use std::collections::HashMap;
use uuid::Uuid;

/// DAO trait for user persistence.
#[cfg_attr(any(test, feature = "test-support"), mockall::automock)]
#[async_trait]
pub trait UserDao: Send + Sync {
    async fn get_user(&self, user_id: &Uuid) -> Result<Option<User>, sqlx::Error>;
    async fn get_user_by_login(&self, login: &str) -> Result<Option<User>, sqlx::Error>;
    async fn find_user_by_email(&self, email: &str) -> Result<Option<User>, sqlx::Error>;
    async fn get_users_by_ids(&self, user_ids: &[Uuid]) -> Result<Vec<User>, sqlx::Error>;
    /// Inserts the user, or refreshes an existing row from a login.
    async fn upsert_user(&self, user: &User) -> Result<(), sqlx::Error>;
    /// One top-level entry of `users.settings`; `None` when the user or the
    /// entry is absent.
    async fn settings_entry(
        &self,
        user_id: &Uuid,
        key: &str,
    ) -> Result<Option<serde_json::Value>, sqlx::Error>;
    /// Shallow-merges the object `patch` into the `key` entry in one statement,
    /// so two writers of different fields keep both. The merged entry, or
    /// `None` when no such user exists.
    async fn merge_settings_entry(
        &self,
        user_id: &Uuid,
        key: &str,
        patch: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>, sqlx::Error>;
    /// Every account, by login.
    async fn list_users(&self) -> Result<Vec<User>, sqlx::Error>;
    async fn list_bot_users_by_app_key(&self) -> Result<HashMap<String, String>, sqlx::Error>;
    async fn upsert_provider_id(
        &self,
        user_id: &Uuid,
        provider: &str,
        provider_user_id: &str,
    ) -> Result<(), sqlx::Error>;
    /// Resolves a legacy provider id (the old `users.id`, preserved in
    /// `user_provider_ids.provider_user_id`) to a user, regardless of provider
    /// — keeps pre-migration references (e.g. committed `runAsUserId`)
    /// resolving to the new internal uuid.
    async fn find_user_by_legacy_id(
        &self,
        provider_user_id: &str,
    ) -> Result<Option<User>, sqlx::Error>;
    /// The `provider|subject` keys `user_id` signs in by, from its own row,
    /// `user_provider_ids` and `oidc_identities`; empty for no such user.
    async fn sign_in_keys(&self, user_id: &Uuid) -> Result<Vec<String>, sqlx::Error>;
    /// [`Self::sign_in_keys`] for each of `user_ids`, in one query.
    async fn sign_in_keys_of(
        &self,
        user_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<String>>, sqlx::Error>;
    /// The account that signs in as `provider|subject`.
    async fn find_user_by_sign_in_key(
        &self,
        provider: &str,
        subject: &str,
    ) -> Result<Option<User>, sqlx::Error>;
}

/// PostgreSQL implementation of [`UserDao`].
pub struct PgUserDao(pub DbPool);

#[async_trait]
impl UserDao for PgUserDao {
    async fn get_user(&self, user_id: &Uuid) -> Result<Option<User>, sqlx::Error> {
        sqlx::query_as::<_, User>(AssertSqlSafe(format!(
            "SELECT {USER_COLUMNS} FROM users WHERE id = $1"
        )))
        .bind(user_id)
        .fetch_optional(&self.0)
        .await
    }

    async fn get_users_by_ids(&self, user_ids: &[Uuid]) -> Result<Vec<User>, sqlx::Error> {
        if user_ids.is_empty() {
            return Ok(Vec::new());
        }
        sqlx::query_as::<_, User>(AssertSqlSafe(format!(
            "SELECT {USER_COLUMNS} FROM users WHERE id = ANY($1)"
        )))
        .bind(user_ids)
        .fetch_all(&self.0)
        .await
    }

    async fn find_user_by_email(&self, email: &str) -> Result<Option<User>, sqlx::Error> {
        sqlx::query_as::<_, User>(AssertSqlSafe(format!(
            "SELECT {USER_COLUMNS} FROM users \
                 WHERE email_normalized = lower(btrim($1)) AND NOT is_bot"
        )))
        .bind(email)
        .fetch_optional(&self.0)
        .await
    }

    async fn upsert_user(&self, user: &User) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"
            INSERT INTO users (id, login, email, name, avatar_url, provider, provider_user_id, created_at, last_login_at, is_bot)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
            ON CONFLICT (id) DO UPDATE SET
                login = EXCLUDED.login,
                email = COALESCE(users.email, EXCLUDED.email),
                name = EXCLUDED.name,
                avatar_url = EXCLUDED.avatar_url,
                provider_user_id = COALESCE(EXCLUDED.provider_user_id, users.provider_user_id),
                last_login_at = EXCLUDED.last_login_at,
                is_bot = EXCLUDED.is_bot
            "#,
        )
        .bind(user.id)
        .bind(&user.login)
        .bind(&user.email)
        .bind(&user.name)
        .bind(&user.avatar_url)
        .bind(&user.provider)
        .bind(&user.provider_user_id)
        .bind(user.created_at)
        .bind(user.last_login_at)
        .bind(user.is_bot)
        .execute(&self.0)
        .await?;
        Ok(())
    }

    async fn settings_entry(
        &self,
        user_id: &Uuid,
        key: &str,
    ) -> Result<Option<serde_json::Value>, sqlx::Error> {
        sqlx::query_scalar("SELECT settings -> $2 FROM users WHERE id = $1")
            .bind(user_id)
            .bind(key)
            .fetch_optional(&self.0)
            .await
            .map(Option::flatten)
    }

    async fn merge_settings_entry(
        &self,
        user_id: &Uuid,
        key: &str,
        patch: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>, sqlx::Error> {
        // `jsonb_typeof` guards a non-object entry, which `||` would turn into
        // an array rather than merge.
        sqlx::query_scalar(
            r#"
            UPDATE users
            SET settings = jsonb_set(
                settings,
                ARRAY[$2],
                CASE WHEN jsonb_typeof(settings -> $2) = 'object'
                     THEN settings -> $2 ELSE '{}'::jsonb END || $3
            )
            WHERE id = $1
            RETURNING settings -> $2
            "#,
        )
        .bind(user_id)
        .bind(key)
        .bind(patch)
        .fetch_optional(&self.0)
        .await
    }

    async fn list_users(&self) -> Result<Vec<User>, sqlx::Error> {
        sqlx::query_as::<_, User>(AssertSqlSafe(format!(
            "SELECT {USER_COLUMNS} FROM users ORDER BY login ASC"
        )))
        .fetch_all(&self.0)
        .await
    }

    async fn list_bot_users_by_app_key(&self) -> Result<HashMap<String, String>, sqlx::Error> {
        let rows: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT id, provider_user_id FROM users \
             WHERE is_bot = true AND provider_user_id LIKE 'bot:%'",
        )
        .fetch_all(&self.0)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, provider_user_id)| {
                provider_user_id
                    .strip_prefix("bot:")
                    .map(|app_key| (app_key.to_string(), id.to_string()))
            })
            .collect())
    }

    async fn get_user_by_login(&self, login: &str) -> Result<Option<User>, sqlx::Error> {
        // `login` is not unique — the same handle can exist per provider.
        sqlx::query_as::<_, User>(AssertSqlSafe(format!(
            "SELECT {USER_COLUMNS} FROM users WHERE login = $1 ORDER BY created_at ASC LIMIT 1"
        )))
        .bind(login)
        .fetch_optional(&self.0)
        .await
    }

    async fn upsert_provider_id(
        &self,
        user_id: &Uuid,
        provider: &str,
        provider_user_id: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"INSERT INTO user_provider_ids (user_id, provider, provider_user_id)
               VALUES ($1, $2, $3)
               ON CONFLICT (user_id, provider) DO UPDATE
               SET provider_user_id = EXCLUDED.provider_user_id"#,
        )
        .bind(user_id)
        .bind(provider)
        .bind(provider_user_id)
        .execute(&self.0)
        .await?;
        Ok(())
    }

    async fn find_user_by_legacy_id(
        &self,
        provider_user_id: &str,
    ) -> Result<Option<User>, sqlx::Error> {
        sqlx::query_as::<_, User>(
            r#"SELECT u.* FROM users u
               JOIN user_provider_ids p ON u.id = p.user_id
               WHERE p.provider_user_id = $1
               ORDER BY p.created_at ASC
               LIMIT 1"#,
        )
        .bind(provider_user_id)
        .fetch_optional(&self.0)
        .await
    }

    async fn sign_in_keys(&self, user_id: &Uuid) -> Result<Vec<String>, sqlx::Error> {
        Ok(self
            .sign_in_keys_of(std::slice::from_ref(user_id))
            .await?
            .remove(user_id)
            .unwrap_or_default())
    }

    async fn sign_in_keys_of(
        &self,
        user_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<String>>, sqlx::Error> {
        let rows: Vec<(Uuid, String)> = sqlx::query_as(
            r#"SELECT id, provider || '|' || provider_user_id FROM users
                WHERE id = ANY($1) AND provider_user_id IS NOT NULL
               UNION
               SELECT user_id, provider || '|' || provider_user_id FROM user_provider_ids
                WHERE user_id = ANY($1)
               UNION
               SELECT user_id, provider_id || '|' || subject FROM oidc_identities
                WHERE user_id = ANY($1)"#,
        )
        .bind(user_ids)
        .fetch_all(&self.0)
        .await?;
        let mut keys: HashMap<Uuid, Vec<String>> = HashMap::new();
        for (id, key) in rows {
            keys.entry(id).or_default().push(key);
        }
        Ok(keys)
    }

    async fn find_user_by_sign_in_key(
        &self,
        provider: &str,
        subject: &str,
    ) -> Result<Option<User>, sqlx::Error> {
        sqlx::query_as::<_, User>(AssertSqlSafe(format!(
            r#"SELECT {USER_COLUMNS} FROM users WHERE id = (
                   SELECT user_id FROM user_provider_ids
                    WHERE provider = $1 AND provider_user_id = $2
                   UNION ALL
                   SELECT user_id FROM oidc_identities WHERE provider_id = $1 AND subject = $2
                   UNION ALL
                   SELECT id FROM users WHERE provider = $1 AND provider_user_id = $2
                   LIMIT 1)"#
        )))
        .bind(provider)
        .bind(subject)
        .fetch_optional(&self.0)
        .await
    }
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "users_dao_tests.rs"]
mod db_tests;
