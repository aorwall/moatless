//! Resolve an account's [`Access`] from `auth.users`, caching it per account.

use std::sync::Arc;
use std::time::Duration;

use moatless_types::user::DeclaredUser;
use moka::future::Cache;
use uuid::Uuid;

use super::declared::{Access, DeclaredUsers};
use super::users_dao::UserDao;

/// Every check of a user's role or status goes through here; `users` stores
/// neither.
pub struct UserAccess {
    declared: Arc<DeclaredUsers>,
    users: Arc<dyn UserDao>,
    /// Bounded by `AUTH_CACHE_TTL_SECS`: a sign-in on another replica can add
    /// a key this one cached the account without.
    cache: Cache<Uuid, Access>,
}

impl UserAccess {
    pub(crate) fn new(
        declared: Arc<DeclaredUsers>,
        users: Arc<dyn UserDao>,
        ttl_secs: u64,
    ) -> Self {
        Self {
            declared,
            users,
            cache: Cache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(ttl_secs.max(1)))
                .build(),
        }
    }

    pub fn declared(&self) -> &DeclaredUsers {
        &self.declared
    }

    /// The access of `user_id`; [`Access::UNLISTED`] for an account that
    /// does not exist.
    pub async fn of(&self, user_id: &Uuid) -> Result<Access, sqlx::Error> {
        if let Some(access) = self.cache.get(user_id).await {
            return Ok(access);
        }
        let keys = self.users.sign_in_keys(user_id).await?;
        let access = self.declared.access(keys.iter().map(String::as_str));
        self.cache.insert(*user_id, access).await;
        Ok(access)
    }

    /// The `auth.users` entry `user_id` is declared by, if any, and whether
    /// it holds a built-in admin's key.
    pub async fn entry(&self, user_id: &Uuid) -> Result<(Option<DeclaredUser>, bool), sqlx::Error> {
        let keys = self.users.sign_in_keys(user_id).await?;
        let keys = || keys.iter().map(String::as_str);
        Ok((
            self.declared.entry(keys()).cloned(),
            self.declared.is_built_in(keys()),
        ))
    }

    /// The access of each of `user_ids`, read in one query.
    pub async fn of_all(
        &self,
        user_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Access>, sqlx::Error> {
        let keys = self.users.sign_in_keys_of(user_ids).await?;
        Ok(user_ids
            .iter()
            .map(|id| {
                let access = keys.get(id).map_or(Access::UNLISTED, |keys| {
                    self.declared.access(keys.iter().map(String::as_str))
                });
                (*id, access)
            })
            .collect())
    }

    /// The id `user_id` is known by at `provider`, from its `auth.users` entry.
    pub async fn id_at(
        &self,
        user_id: &Uuid,
        provider: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        let keys = self.users.sign_in_keys(user_id).await?;
        Ok(self
            .declared
            .id_at(keys.iter().map(String::as_str), provider))
    }

    /// Every `(provider, id)` `auth.users` declares for `user_id`, its sign-in
    /// identity first; empty for an account it does not list.
    pub async fn provider_ids(&self, user_id: &Uuid) -> Result<Vec<(String, String)>, sqlx::Error> {
        let keys = self.users.sign_in_keys(user_id).await?;
        Ok(self.declared.ids(keys.iter().map(String::as_str)))
    }

    /// Drop `user_id`'s cached access, after a sign-in gave it a new key.
    pub async fn forget(&self, user_id: &Uuid) {
        self.cache.invalidate(user_id).await;
    }
}

/// A [`UserAccess`] that answers `access` for every account, for tests.
#[cfg(test)]
pub(crate) fn granting(access: super::declared::Access) -> Arc<UserAccess> {
    use moatless_types::user::DeclaredUser;

    const KEY: &str = "local|local:anyone@example.com";
    let mut auth = moatless_core::config::Config::test_minimal().auth;
    auth.declared_users = vec![DeclaredUser {
        identity: Some(KEY.to_string()),
        role: Some(access.role),
        status: Some(access.status),
        ..DeclaredUser::default()
    }];
    let mut users = super::users_dao::MockUserDao::new();
    users
        .expect_sign_in_keys()
        .returning(|_| Ok(vec![KEY.to_string()]));
    users
        .expect_sign_in_keys_of()
        .returning(|ids| Ok(ids.iter().map(|id| (*id, vec![KEY.to_string()])).collect()));
    Arc::new(UserAccess::new(
        Arc::new(DeclaredUsers::new(&auth)),
        Arc::new(users),
        60,
    ))
}
