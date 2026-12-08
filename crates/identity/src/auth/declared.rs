//! What Helm's `auth.users` says about an account: whether it may sign in,
//! its role, and its ids at the Adapter providers.
//!
//! None of it is stored. An account is matched to its entry by its sign-in
//! keys, the `provider|subject` pairs its rows carry; see
//! [`super::users_dao::UserDao::sign_in_keys`].

use std::collections::HashMap;

use moatless_types::auth::{AuthConfig, AuthProvider};
use moatless_types::user::{DeclaredUser, UserRole, UserStatus};

/// What a user may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access {
    pub role: UserRole,
    pub status: UserStatus,
}

impl Default for Access {
    fn default() -> Self {
        Self::UNLISTED
    }
}

impl Access {
    /// An account `auth.users` does not list: refused at sign-in and on every
    /// request, as a disabled one is.
    pub const UNLISTED: Self = Self {
        role: UserRole::User,
        status: UserStatus::Disabled,
    };

    pub(crate) const BUILT_IN_ADMIN: Self = Self {
        role: UserRole::Admin,
        status: UserStatus::Active,
    };

    pub fn is_active(self) -> bool {
        self.status == UserStatus::Active
    }

    pub fn is_admin(self) -> bool {
        self.role == UserRole::Admin
    }

    /// The lesser of `self` and `other` in each of role and status.
    fn narrowest(self, other: Self) -> Self {
        Self {
            role: if self.is_admin() {
                other.role
            } else {
                self.role
            },
            status: if self.is_active() {
                other.status
            } else {
                self.status
            },
        }
    }
}

/// The sign-in key of the account `TEST_API_KEY` seeds; see
/// `crate::auth::test_user`.
pub(crate) const TEST_USER_KEY: &str = "api-key|test-api-user";

/// `auth.users`, indexed for lookup.
#[derive(Debug, Default)]
pub struct DeclaredUsers {
    by_key: HashMap<String, DeclaredUser>,
    /// `(provider, id)` to the sign-in key of the entry declaring it.
    by_link: HashMap<(String, String), String>,
    /// Accounts the deployment seeds itself and `auth.users` never lists:
    /// the local bootstrap admin and the `TEST_API_KEY` user.
    built_in_admins: Vec<String>,
}

impl DeclaredUsers {
    pub fn new(auth: &AuthConfig) -> Self {
        let mut by_key = HashMap::new();
        let mut by_link = HashMap::new();
        for user in &auth.declared_users {
            let Some(key) = user.sign_in_key() else {
                continue;
            };
            for (provider, id) in &user.provider_ids {
                by_link.insert((provider.clone(), id.clone()), key.clone());
            }
            by_key.insert(key, user.clone());
        }
        let mut built_in_admins = Vec::new();
        if let Some(email) = auth
            .admin_email
            .as_deref()
            .filter(|_| auth.provider == AuthProvider::Local || auth.break_glass_enabled)
        {
            built_in_admins.push(format!("local|local:{}", email.trim().to_lowercase()));
        }
        if auth.test_api_key.is_some() {
            built_in_admins.push(TEST_USER_KEY.to_string());
        }
        Self {
            by_key,
            by_link,
            built_in_admins,
        }
    }

    /// The access of an account holding `keys`: the narrowest of every entry
    /// they match, a built-in admin's, or [`Access::UNLISTED`].
    ///
    /// Every match counts, rather than the first: `keys` arrive in no order,
    /// so two entries for one account would otherwise flip its access between
    /// cache refills and replicas.
    pub fn access<'a>(&self, keys: impl IntoIterator<Item = &'a str>) -> Access {
        let mut built_in = false;
        let mut matched: Option<Access> = None;
        for key in keys {
            if let Some(user) = self.by_key.get(key) {
                let next = Access {
                    role: user.effective_role(),
                    status: user.effective_status(),
                };
                matched = Some(matched.map_or(next, |m| m.narrowest(next)));
            }
            built_in |= self.built_in_admins.iter().any(|k| k == key);
        }
        match matched {
            Some(access) => access,
            None if built_in => Access::BUILT_IN_ADMIN,
            None => Access::UNLISTED,
        }
    }

    /// Whether one of `keys` is a built-in admin's: the bootstrap admin or
    /// the `TEST_API_KEY` user.
    pub fn is_built_in<'a>(&self, keys: impl IntoIterator<Item = &'a str>) -> bool {
        keys.into_iter()
            .any(|key| self.built_in_admins.iter().any(|k| k == key))
    }

    /// Whether `key` may sign in for the first time.
    pub fn admits(&self, key: &str) -> bool {
        self.access([key]).is_active()
    }

    /// The entry an account holding `keys` is declared by; of two, the one
    /// with the smaller sign-in key, so the answer does not hang on row order.
    pub fn entry<'a>(&self, keys: impl IntoIterator<Item = &'a str>) -> Option<&DeclaredUser> {
        self.matched(keys).map(|(_, user)| user)
    }

    fn matched<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a str>,
    ) -> Option<(&str, &DeclaredUser)> {
        keys.into_iter()
            .filter_map(|key| self.by_key.get_key_value(key))
            .min_by(|a, b| a.0.cmp(b.0))
            .map(|(key, user)| (key.as_str(), user))
    }

    /// The sign-in key of the user whose id at `provider` is `id`: a declared
    /// `providerIds` link, or the sign-in key itself when `provider` is the
    /// entry's sign-in provider.
    pub fn key_at(&self, provider: &str, id: &str) -> Option<&str> {
        if let Some(key) = self.by_link.get(&(provider.to_string(), id.to_string())) {
            return Some(key);
        }
        self.by_key
            .get_key_value(&format!("{provider}|{id}"))
            .map(|(key, _)| key.as_str())
    }

    /// The id the account holding `keys` is known by at `provider`, from the
    /// [`Self::entry`] it is declared by.
    pub fn id_at<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a str>,
        provider: &str,
    ) -> Option<String> {
        self.ids(keys)
            .into_iter()
            .find_map(|(p, id)| (p == provider).then_some(id))
    }

    /// The sign-in identity and every `providerIds` link of the
    /// [`Self::entry`] an account holding `keys` is declared by.
    pub fn ids<'a>(&self, keys: impl IntoIterator<Item = &'a str>) -> Vec<(String, String)> {
        let Some((key, user)) = self.matched(keys) else {
            return Vec::new();
        };
        let (provider, subject) = key.split_once('|').unwrap_or_default();
        std::iter::once((provider.to_string(), subject.to_string()))
            .chain(user.provider_ids.clone())
            .collect()
    }

    /// Every declared entry.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &DeclaredUser)> {
        self.by_key.iter().map(|(key, user)| (key.as_str(), user))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declared(json: &str, provider: AuthProvider) -> DeclaredUsers {
        let mut auth = moatless_core::config::Config::test_minimal().auth;
        auth.provider = provider;
        auth.admin_email = Some("Admin@Example.com".into());
        auth.declared_users = serde_json::from_str(json).unwrap();
        DeclaredUsers::new(&auth)
    }

    #[test]
    fn a_listed_account_takes_its_entry() {
        let users = declared(
            r#"[{"identity":"github|1","role":"admin"},{"identity":"corp|2","status":"disabled"}]"#,
            AuthProvider::Oidc,
        );
        assert_eq!(users.access(["github|1"]), Access::BUILT_IN_ADMIN);
        assert_eq!(
            users.access(["corp|2"]),
            Access {
                role: UserRole::User,
                status: UserStatus::Disabled
            }
        );
        assert!(!users.admits("corp|2"));
    }

    #[test]
    fn an_unlisted_account_is_refused() {
        let users = declared(r#"[{"identity":"github|1"}]"#, AuthProvider::Oidc);
        assert_eq!(users.access(["github|9", "slack|U1"]), Access::UNLISTED);
        assert!(!users.admits("github|9"));
    }

    #[test]
    fn the_bootstrap_admin_is_built_in_only_with_local_sign_in() {
        let local = declared("[]", AuthProvider::Local);
        assert_eq!(
            local.access(["local|local:admin@example.com"]),
            Access::BUILT_IN_ADMIN
        );
        let oidc = declared("[]", AuthProvider::Oidc);
        assert_eq!(
            oidc.access(["local|local:admin@example.com"]),
            Access::UNLISTED
        );
    }

    #[test]
    fn an_account_matching_two_entries_takes_the_narrowest_in_any_order() {
        let users = declared(
            r#"[{"identity":"corp|1","role":"admin"},
                {"identity":"local|local:a@x.io","status":"disabled","providerIds":{"slack":"U1"}}]"#,
            AuthProvider::Oidc,
        );
        let narrowest = Access {
            role: UserRole::User,
            status: UserStatus::Disabled,
        };
        assert_eq!(users.access(["corp|1", "local|local:a@x.io"]), narrowest);
        assert_eq!(users.access(["local|local:a@x.io", "corp|1"]), narrowest);
        assert_eq!(
            users.ids(["local|local:a@x.io", "corp|1"]),
            users.ids(["corp|1", "local|local:a@x.io"])
        );
    }

    #[test]
    fn a_link_resolves_both_ways() {
        let users = declared(
            r#"[{"identity":"github|1","providerIds":{"slack":"U1"}},{"bot":{"appKey":"dev"}}]"#,
            AuthProvider::GitHubApp,
        );
        assert_eq!(users.key_at("slack", "U1"), Some("github|1"));
        assert_eq!(users.key_at("github", "1"), Some("github|1"));
        assert_eq!(users.key_at("slack", "U2"), None);
        assert_eq!(users.id_at(["github|1"], "slack").as_deref(), Some("U1"));
        assert_eq!(users.id_at(["github|1"], "github").as_deref(), Some("1"));
        assert_eq!(users.id_at(["github|1"], "linear"), None);
        assert_eq!(
            users.ids(["slack|U9", "github|1"]),
            [("github".into(), "1".into()), ("slack".into(), "U1".into())]
        );
        assert_eq!(
            users.access(["github_app|bot:dev"]).status,
            UserStatus::Active
        );
    }
}
