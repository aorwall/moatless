//! The Forgejo instances a deployment declares in Helm's `connections`.
//!
//! Forgejo is self-hostable, so "Forgejo" names no single host and no single
//! application. A repository's git URL names the host, and that host selects
//! the application its connect flow runs against.

use std::collections::HashMap;
use std::sync::{PoisonError, RwLock};

use chrono::{DateTime, Utc};
use moatless_core::declared_connections::DeclaredConnections;

/// A Forgejo instance's OAuth2 application, opened for use.
///
/// Held only for the duration of one call: [`Self::client_secret`] is plaintext
/// and nothing caches it.
pub struct ForgejoOAuthApp {
    pub host: String,
    pub client_id: String,
    pub client_secret: String,
}

/// What an admin screen may see about a declared instance.
pub struct RegisteredForgejoInstance {
    pub host: String,
    /// `None` for an instance declared without `oauth`: a PAT is the only way
    /// to connect to it.
    pub client_id: Option<String>,
    pub ca_bundle_pem: Option<String>,
    /// When this process read the declaration.
    pub updated_at: DateTime<Utc>,
}

/// The base URL every REST and OAuth call against `host` is built on.
///
/// HTTPS always: `host` is parsed from a Workspace-controlled remote URL, and
/// honouring a scheme from there would let one downgrade the connection its own
/// credential travels over.
pub fn base_url(host: &str) -> String {
    format!("https://{host}")
}

/// The `redirect_uri` every authorization request carries, and the one each
/// registered Forgejo application must list.
///
/// Derived from the frontend origin: the browser reaches this API through the
/// frontend host, which proxies `/api` and is where the `oauth_state` cookie is
/// set.
pub fn callback_url(frontend_url: &str) -> String {
    format!(
        "{}/api/v1/auth/forgejo/callback",
        frontend_url.trim_end_matches('/')
    )
}

/// `host` as it is stored and compared: lowercased, with any scheme, path,
/// query, fragment or trailing dot removed.
pub fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// One forgejo entry of Helm's `connections`.
struct DeclaredInstance {
    oauth: Option<(String, String)>,
    ca_bundle_pem: Option<String>,
    bot_token: Option<String>,
    bot_password: Option<String>,
}

/// What signs a host's bot in to Forgejo's web UI: its token names the login,
/// its password opens the session.
pub struct ForgejoWebSignIn {
    pub token: String,
    pub password: String,
}

/// The Forgejo instances Helm's `connections` declares, keyed by host.
pub struct ForgejoInstances {
    instances: HashMap<String, DeclaredInstance>,
    /// Each host's bot user id, resolved from its `bot.user` at startup.
    bots: RwLock<HashMap<String, String>>,
    loaded_at: DateTime<Utc>,
}

impl ForgejoInstances {
    pub fn from_declared(connections: &DeclaredConnections) -> Self {
        let instances = connections
            .forgejo()
            .map(|(_, forgejo)| {
                (
                    normalize_host(&forgejo.host),
                    DeclaredInstance {
                        oauth: forgejo
                            .oauth
                            .as_ref()
                            .map(|o| (o.client_id.clone(), o.client_secret.clone())),
                        ca_bundle_pem: forgejo.ca_bundle_pem.clone(),
                        bot_token: forgejo.bot.as_ref().map(|bot| bot.token.clone()),
                        bot_password: forgejo.bot.as_ref().and_then(|bot| bot.password.clone()),
                    },
                )
            })
            .collect();
        Self {
            instances,
            bots: RwLock::default(),
            loaded_at: Utc::now(),
        }
    }

    /// Whether `host` is a declared instance.
    pub fn declared(&self, host: &str) -> bool {
        self.instances.contains_key(&normalize_host(host))
    }

    /// The application declared for `host`, `None` when the entry has no
    /// `oauth` (a PAT is the only way to connect) or no entry names `host`.
    pub fn app(&self, host: &str) -> Option<ForgejoOAuthApp> {
        let host = normalize_host(host);
        let (client_id, client_secret) = self.instances.get(&host)?.oauth.clone()?;
        Some(ForgejoOAuthApp {
            host,
            client_id,
            client_secret,
        })
    }

    /// Whether `host` has an application to connect through.
    pub fn app_available(&self, host: &str) -> bool {
        self.instances
            .get(&normalize_host(host))
            .is_some_and(|instance| instance.oauth.is_some())
    }

    /// The PEM bundle `host` is trusted with on top of the platform's roots.
    pub fn ca_bundle(&self, host: &str) -> Option<String> {
        self.instances
            .get(&normalize_host(host))
            .and_then(|instance| instance.ca_bundle_pem.clone())
    }

    /// Every declared instance, sorted by host.
    pub fn list(&self) -> Vec<RegisteredForgejoInstance> {
        let mut listed: Vec<_> = self
            .instances
            .iter()
            .map(|(host, instance)| RegisteredForgejoInstance {
                host: host.clone(),
                client_id: instance.oauth.as_ref().map(|(id, _)| id.clone()),
                ca_bundle_pem: instance.ca_bundle_pem.clone(),
                updated_at: self.loaded_at,
            })
            .collect();
        listed.sort_by(|a, b| a.host.cmp(&b.host));
        listed
    }

    /// Records `user_id` as `host`'s bot, whose token is the entry's
    /// `bot.tokenSecretRef`.
    pub fn set_bot(&self, host: &str, user_id: &str) {
        self.bots
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(normalize_host(host), user_id.to_string());
    }

    /// Whether `user_id` is `host`'s declared bot.
    pub fn is_bot(&self, host: &str, user_id: &str) -> bool {
        self.bots
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&normalize_host(host))
            .is_some_and(|bot| bot == user_id)
    }

    /// The declared token of `host`'s bot when `user_id` is that bot.
    pub fn bot_token(&self, host: &str, user_id: &str) -> Option<String> {
        if !self.is_bot(host, user_id) {
            return None;
        }
        self.instances.get(&normalize_host(host))?.bot_token.clone()
    }

    /// `host`'s bot's web sign-in, `None` unless its entry declares both a
    /// token and a password.
    pub fn web_sign_in(&self, host: &str) -> Option<ForgejoWebSignIn> {
        let instance = self.instances.get(&normalize_host(host))?;
        Some(ForgejoWebSignIn {
            token: instance.bot_token.clone()?,
            password: instance.bot_password.clone()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use moatless_core::declared_connections::{
        DeclaredConnection, DeclaredProvider, ForgejoBot, ForgejoConnection,
    };
    use moatless_types::user::UserRef;

    use super::*;

    fn with_bot() -> ForgejoInstances {
        ForgejoInstances::from_declared(&DeclaredConnections {
            entries: vec![DeclaredConnection {
                key: "forgejo".into(),
                run_as: None,
                provider: DeclaredProvider::Forgejo(ForgejoConnection {
                    host: "git.acme.dev".into(),
                    oauth: None,
                    bot: Some(ForgejoBot {
                        user: UserRef::Identity("forgejo|bot".into()),
                        token: "bot-token".into(),
                        password: Some("bot-password".into()),
                    }),
                    webhook_secret: "unused".into(),
                    organizations: vec![],
                    ca_bundle_pem: None,
                    webhook_base_url: None,
                }),
            }],
        })
    }

    #[test]
    fn no_user_gets_the_bot_token_before_the_bot_is_resolved() {
        assert_eq!(with_bot().bot_token("git.acme.dev", "user-bot"), None);
    }

    #[test]
    fn only_the_resolved_bot_gets_the_declared_token() {
        let instances = with_bot();
        instances.set_bot("git.acme.dev", "user-bot");
        assert_eq!(
            instances.bot_token("git.acme.dev", "user-bot").as_deref(),
            Some("bot-token")
        );
        assert_eq!(instances.bot_token("git.acme.dev", "user-other"), None);
    }

    #[test]
    fn the_bot_token_matches_a_host_written_as_a_url() {
        let instances = with_bot();
        instances.set_bot("https://Git.Acme.dev/", "user-bot");
        assert_eq!(
            instances
                .bot_token("https://Git.Acme.dev/", "user-bot")
                .as_deref(),
            Some("bot-token")
        );
        assert!(instances.is_bot("git.acme.dev", "user-bot"));
    }

    #[test]
    fn the_web_sign_in_pairs_the_bot_token_with_its_password() {
        let sign_in = with_bot().web_sign_in("https://Git.Acme.dev/").unwrap();
        assert_eq!(
            (sign_in.token.as_str(), sign_in.password.as_str()),
            ("bot-token", "bot-password")
        );
        assert!(with_bot().web_sign_in("codeberg.org").is_none());
    }

    #[test]
    fn a_host_normalizes_to_what_a_remote_url_parses_to() {
        assert_eq!(normalize_host("https://Git.Acme.dev/"), "git.acme.dev");
        assert_eq!(normalize_host(" codeberg.org "), "codeberg.org");
        assert_eq!(normalize_host("git.acme.dev:3000"), "git.acme.dev:3000");
        assert_eq!(normalize_host("git.acme.dev?next=/x"), "git.acme.dev");
        assert_eq!(normalize_host("https://git.acme.dev#top"), "git.acme.dev");
    }

    #[test]
    fn the_callback_url_is_one_path_under_the_frontend_origin() {
        assert_eq!(
            callback_url("https://app.example/"),
            "https://app.example/api/v1/auth/forgejo/callback"
        );
    }

    #[test]
    fn a_base_url_is_https_whatever_the_host_was_written_as() {
        // A Workspace controls the remote URL, so honouring a scheme from it
        // would let one downgrade the connection its credential travels over.
        assert_eq!(base_url("git.acme.dev"), "https://git.acme.dev");
    }
}
