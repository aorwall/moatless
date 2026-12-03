//! The user directory, read only: Helm's `auth.users` configures every user.

use clap::Subcommand;
use moatless_api_schemas::auth::UserListResponse;

use crate::client::{ClientError, MoatClient};
use crate::output;

#[derive(Subcommand)]
pub enum UserAction {
    /// List users — login, display name, email, bot, and status
    List {
        /// Include the disabled accounts, which are hidden by default
        #[arg(long)]
        include_disabled: bool,
    },
    /// List the provider ids `auth.users` declares for a user
    GetProviderIds {
        /// Moatless username (login), or the user id as `user list` reports it
        user: String,
    },
    /// Set the provider token a bot user acts with (admin-only). Tasks run as
    /// the bot present it through the backend's proxies. Pipe the token on
    /// stdin.
    SetToken {
        /// The bot's login (e.g. `soap-agentops[bot]`) or user id
        user: String,
        /// The provider the token is for (e.g. `forgejo`)
        #[arg(long)]
        provider: String,
        /// The instance, for a provider kept per instance such as Forgejo
        #[arg(long)]
        host: Option<String>,
    },
    /// Make the bot its instance's bot without installing a webhook
    /// (admin-only): Tasks' writes there go out as it, crediting their driver.
    /// Run `set-token` first.
    SetBot {
        /// The bot's login or user id
        user: String,
        /// The provider whose instance it serves (e.g. `forgejo`)
        #[arg(long)]
        provider: String,
        /// The instance
        #[arg(long)]
        host: String,
    },
    /// Install a webhook on an organization or repository as the bot, which
    /// becomes the instance's bot (admin-only). Run `set-token` first.
    InstallHook {
        /// The bot's login or user id
        user: String,
        /// The provider to install it on (e.g. `forgejo`)
        #[arg(long)]
        provider: String,
        /// The instance
        #[arg(long)]
        host: String,
        /// The organization whose repositories it covers
        #[arg(long, conflicts_with = "repo", required_unless_present = "repo")]
        org: Option<String>,
        /// One repository, as `owner/name`
        #[arg(long)]
        repo: Option<String>,
        /// Where the instance reaches this backend, when not its frontend URL
        #[arg(long)]
        base_url: Option<String>,
    },
    /// Remove the provider token a bot user acts with (admin-only)
    RemoveToken {
        /// The bot's login or user id
        user: String,
        /// The provider the token is for (e.g. `forgejo`)
        #[arg(long)]
        provider: String,
        /// The instance, for a provider kept per instance such as Forgejo
        #[arg(long)]
        host: Option<String>,
    },
}

pub async fn run(moat: &MoatClient, action: UserAction, json: bool) -> Result<(), ClientError> {
    match action {
        UserAction::List { include_disabled } => {
            let path = if include_disabled {
                "/api/v1/users?includeDisabled=true"
            } else {
                "/api/v1/users"
            };
            let resp = moat.raw_get(path).await?;
            let users = serde_json::from_value::<UserListResponse>(resp)
                .map_err(|e| ClientError::UndecodableResponse(e.to_string()))?
                .users;
            if json {
                output::print_json_typed(&UserListResponse { users });
            } else {
                let rows: Vec<Vec<String>> = users
                    .iter()
                    .map(|u| {
                        vec![
                            u.id.to_string(),
                            u.login.clone(),
                            u.name.clone().unwrap_or_else(|| "-".into()),
                            u.email.clone().unwrap_or_else(|| "-".into()),
                            u.is_bot.to_string(),
                            u.status.to_string(),
                        ]
                    })
                    .collect();
                output::print_table(&["ID", "LOGIN", "NAME", "EMAIL", "BOT", "STATUS"], &rows);
            }
        }

        UserAction::GetProviderIds { user } => {
            let resp = moat.raw_get(&provider_ids_path(&user)).await?;
            output::emit(json, &resp, || {
                let items = resp.as_array().cloned().unwrap_or_default();
                if items.is_empty() {
                    println!("No provider ID mappings found for '{user}'.");
                } else {
                    println!("{:<12} PROVIDER USER ID", "PROVIDER");
                    for item in &items {
                        println!(
                            "{:<12} {}",
                            item["provider"].as_str().unwrap_or(""),
                            item["provider_user_id"].as_str().unwrap_or(""),
                        );
                    }
                }
            });
        }

        UserAction::SetToken {
            user,
            provider,
            host,
        } => {
            let token = crate::commands::input::read_text_or_stdin(None, "Pipe the token")
                .map_err(|e| ClientError::Other(e.to_string()))?;
            if token.is_empty() {
                return Err(ClientError::Other("The token on stdin is empty".into()));
            }
            let body = serde_json::json!({ "token": token, "host": host });
            let resp = moat
                .raw_put(&bot_token_path(&user, &provider, None), &body)
                .await?;
            output::emit(json, &resp, || {
                println!(
                    "'{user}' now acts on {} with the token.",
                    target(&resp, &provider)
                );
            });
        }

        UserAction::SetBot {
            user,
            provider,
            host,
        } => {
            let path = format!(
                "/api/v1/admin/users/{}/provider-bots/{}",
                urlencoding::encode(&user),
                urlencoding::encode(&provider)
            );
            let resp = moat
                .raw_put(&path, &serde_json::json!({ "host": host }))
                .await?;
            output::emit(json, &resp, || {
                println!(
                    "'{user}' is now the {provider} bot of {} (connection {}).",
                    resp["host"].as_str().unwrap_or(&host),
                    resp["connectionId"].as_str().unwrap_or("")
                );
            });
        }

        UserAction::InstallHook {
            user,
            provider,
            host,
            org,
            repo,
            base_url,
        } => {
            let body = serde_json::json!({
                "host": host,
                "organization": org,
                "repository": repo,
                "baseUrl": base_url,
            });
            let path = format!(
                "/api/v1/admin/users/{}/provider-hooks/{}",
                urlencoding::encode(&user),
                urlencoding::encode(&provider)
            );
            let resp = moat.raw_post(&path, &body).await?;
            output::emit(json, &resp, || {
                let verb = if resp["created"].as_bool() == Some(true) {
                    "Installed"
                } else {
                    "Kept the existing"
                };
                println!(
                    "{verb} webhook {} delivering to {}",
                    resp["hookId"],
                    resp["url"].as_str().unwrap_or("")
                );
                if resp["active"].as_bool() == Some(false) {
                    println!(
                        "The webhook is disabled on the instance and delivers nothing: \
                         enable it there."
                    );
                }
            });
        }

        UserAction::RemoveToken {
            user,
            provider,
            host,
        } => {
            let resp = moat
                .raw_delete(&bot_token_path(&user, &provider, host.as_deref()))
                .await?;
            output::emit(json, &resp, || {
                println!(
                    "'{user}' no longer holds a {} token.",
                    target(&resp, &provider)
                );
            });
        }
    }

    Ok(())
}

/// The provider-ids path for `target`, by id when it parses as a uuid.
///
/// A uuid-shaped target is always read as an id, so a login of that shape is
/// unreachable here.
fn provider_ids_path(target: &str) -> String {
    match uuid::Uuid::parse_str(target) {
        Ok(id) => format!("/api/v1/users/by-id/{id}/provider-ids"),
        Err(_) => format!("/api/v1/users/{target}/provider-ids"),
    }
}

/// The admin path for a bot's credential with `provider`.
fn bot_token_path(target: &str, provider: &str, host: Option<&str>) -> String {
    let path = format!(
        "/api/v1/admin/users/{}/provider-tokens/{}",
        urlencoding::encode(target),
        urlencoding::encode(provider)
    );
    match host {
        Some(host) => format!("{path}?host={}", urlencoding::encode(host)),
        None => path,
    }
}

/// The provider a token response names, with its host when it has one.
fn target(resp: &serde_json::Value, provider: &str) -> String {
    match resp["host"].as_str() {
        Some(host) => format!("{provider} at {host}"),
        None => provider.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{bot_token_path, provider_ids_path};

    /// A bot login carries `[` and `]`, which a path segment must escape.
    #[test]
    fn a_bot_login_is_escaped_in_the_token_path() {
        assert_eq!(
            bot_token_path("soap-agentops[bot]", "forgejo", None),
            "/api/v1/admin/users/soap-agentops%5Bbot%5D/provider-tokens/forgejo"
        );
        assert_eq!(
            bot_token_path("bot", "forgejo", Some("git.acme.dev")),
            "/api/v1/admin/users/bot/provider-tokens/forgejo?host=git.acme.dev"
        );
    }

    /// A login is not unique, and the login route always resolves the oldest
    /// row of a shared one — so a duplicate's mappings are only reachable by id.
    #[test]
    fn a_uuid_target_routes_to_the_id_keyed_provider_ids() {
        let id = "0f4f9c4e-7d3a-4a0e-9b6f-0f0c7a1b2c3d";
        assert_eq!(
            provider_ids_path(id),
            format!("/api/v1/users/by-id/{id}/provider-ids")
        );
        assert_eq!(
            provider_ids_path("alice"),
            "/api/v1/users/alice/provider-ids"
        );
    }
}
