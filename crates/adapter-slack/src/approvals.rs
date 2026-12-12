//! Action requests in Slack: posting and rewriting their cards, and reading
//! a click on one back as a Moatless user.
//!
//! Only the Slack connections an Action's `approvedBy.slack` names take part;
//! deciding the answer is the caller's, through `Actions::answer`.

use std::collections::BTreeMap;

use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_core::declared_connections::DeclaredConnections;
use moatless_ports::identity::{LinkedUser, ProviderIdentityLink};
use moatless_types::action_notice::{ActionNotice, PostedNotice, SlackConversation};
use moatless_types::http::HttpTimeouts;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::api::SlackApi;
use super::approval_card::{self, APPROVE, ButtonValue, DECLINE};
use super::signature;

/// One Slack connection cards are posted through.
struct Connection {
    /// The Slack team or enterprise id the connection's app is installed in.
    workspace: String,
    signing_secret: String,
    api: SlackApi,
}

/// The Slack connections Action requests are posted through.
pub struct ApprovalCards {
    connections: BTreeMap<String, Connection>,
    frontend_url: String,
}

/// A click on an Approve or Decline button, by a linked Moatless user.
#[derive(Debug, Clone)]
pub struct Click {
    pub user: LinkedUser,
    /// The clicker's Slack user id, for an ephemeral reply.
    pub slack_user: String,
    pub task_id: String,
    pub request_id: Uuid,
    /// The approval hash the clicked card showed.
    pub shown_hash: String,
    pub approve: bool,
    /// The message the button was on.
    pub posted: PostedNotice,
    /// The thread that message is a reply in, if it is one.
    pub thread_ts: Option<String>,
}

/// What a signed interaction turned out to be.
#[derive(Debug)]
pub enum Received {
    Click(Box<Click>),
    /// The clicker has no Moatless user; they were told so and nothing else
    /// happened.
    Unlinked,
    /// Not a click on an Action card, e.g. another app feature's interaction.
    Ignored,
}

/// Why an interaction was refused before anything was read from it.
#[derive(Debug, thiserror::Error)]
pub enum Refused {
    /// No connection's signing secret signed it, or it is outside the replay
    /// window.
    #[error("the interaction is not signed by a Slack app Actions post through")]
    Unsigned,
    #[error("the interaction came from a Slack workspace its app is not connected for")]
    OtherWorkspace,
    #[error("the interaction payload is malformed: {0}")]
    Malformed(String),
    #[error("the clicker could not be looked up")]
    Directory(#[source] moatless_types::store::StoreError),
}

/// The parts of a `block_actions` payload a click is read from.
#[derive(Deserialize)]
struct Payload {
    team: Option<Id>,
    enterprise: Option<Id>,
    user: Id,
    container: Option<Container>,
    #[serde(default)]
    actions: Vec<Action>,
}

#[derive(Deserialize)]
struct Id {
    id: String,
}

#[derive(Deserialize)]
struct Container {
    channel_id: Option<String>,
    message_ts: Option<String>,
    thread_ts: Option<String>,
}

#[derive(Deserialize)]
struct Action {
    action_id: String,
    #[serde(default)]
    value: String,
}

#[derive(Deserialize)]
struct Form {
    payload: String,
}

impl ApprovalCards {
    /// The cards for the Slack connections keyed `wanted`, each read from
    /// Helm's `connections`. A key naming no Slack connection fails, so a
    /// typo stops startup rather than posting nowhere.
    pub fn from_declared<'a>(
        declared: &DeclaredConnections,
        wanted: impl IntoIterator<Item = &'a str>,
        timeouts: HttpTimeouts,
        frontend_url: &str,
    ) -> Result<Self, String> {
        let mut connections = BTreeMap::new();
        for key in wanted {
            let (_, slack) = declared
                .slack()
                .find(|(entry, _)| entry.key == key)
                .ok_or_else(|| format!("`{key}` is not a Slack entry in Helm's `connections`"))?;
            connections.insert(
                key.to_string(),
                Connection {
                    workspace: slack.workspace.clone(),
                    signing_secret: slack.signing_secret.clone(),
                    api: SlackApi::new(&slack.bot_token, timeouts),
                },
            );
        }
        Ok(Self {
            connections,
            frontend_url: frontend_url.trim_end_matches('/').to_string(),
        })
    }

    /// Post `notice` in `to`, as a reply when it names a thread.
    pub async fn post(
        &self,
        to: &SlackConversation,
        notice: &ActionNotice,
    ) -> Result<PostedNotice, AdapterError> {
        let card = approval_card::render(notice, self.task_url(notice).as_deref());
        let ts = self
            .connection(&to.connection)?
            .api
            .post_blocks(
                &to.channel,
                to.thread_ts.as_deref(),
                &card.text,
                &card.blocks,
            )
            .await?;
        Ok(PostedNotice {
            connection: to.connection.clone(),
            channel: to.channel.clone(),
            ts,
        })
    }

    /// Rewrite the message at `posted` to show `notice`.
    pub async fn update(
        &self,
        posted: &PostedNotice,
        notice: &ActionNotice,
    ) -> Result<(), AdapterError> {
        let card = approval_card::render(notice, self.task_url(notice).as_deref());
        self.connection(&posted.connection)?
            .api
            .update_blocks(&posted.channel, &posted.ts, &card.text, &card.blocks)
            .await
    }

    /// Show `text` to the clicker of `click` alone. `text` is escaped here.
    pub async fn tell(&self, click: &Click, text: &str) -> Result<(), AdapterError> {
        self.connection(&click.posted.connection)?
            .api
            .post_ephemeral(
                &click.posted.channel,
                click.thread_ts.as_deref(),
                &click.slack_user,
                &approval_card::escape(text),
            )
            .await
    }

    /// Read one interaction request. Its signature and timestamp are checked
    /// against each connection's signing secret before the body is parsed,
    /// its workspace against that connection's, and its clicker is resolved
    /// only through `users`' Slack links.
    pub async fn receive(
        &self,
        users: &dyn ProviderIdentityLink,
        timestamp: &str,
        signed: &str,
        body: &[u8],
    ) -> Result<Received, Refused> {
        let (key, connection) = self
            .connections
            .iter()
            .find(|(_, c)| {
                signature::verify_signature(&c.signing_secret, timestamp, body, signed).is_ok()
            })
            .ok_or(Refused::Unsigned)?;
        let form: Form =
            serde_urlencoded::from_bytes(body).map_err(|e| Refused::Malformed(e.to_string()))?;
        let payload: Value =
            serde_json::from_str(&form.payload).map_err(|e| Refused::Malformed(e.to_string()))?;
        if payload.get("type").and_then(Value::as_str) != Some("block_actions") {
            return Ok(Received::Ignored);
        }
        let payload: Payload =
            serde_json::from_value(payload).map_err(|e| Refused::Malformed(e.to_string()))?;
        let same = |id: &Option<Id>| {
            id.as_ref()
                .is_some_and(|id| id.id.eq_ignore_ascii_case(&connection.workspace))
        };
        if !same(&payload.team) && !same(&payload.enterprise) {
            return Err(Refused::OtherWorkspace);
        }
        let Some((approve, value)) = payload.actions.first().and_then(|action| {
            let approve = match action.action_id.as_str() {
                APPROVE => true,
                DECLINE => false,
                _ => return None,
            };
            Some((
                approve,
                serde_json::from_str::<ButtonValue>(&action.value).ok()?,
            ))
        }) else {
            return Ok(Received::Ignored);
        };
        let request_id =
            Uuid::parse_str(&value.request_id).map_err(|e| Refused::Malformed(e.to_string()))?;
        let (Some(channel), Some(ts), thread_ts) =
            payload.container.map_or((None, None, None), |c| {
                (c.channel_id, c.message_ts, c.thread_ts)
            })
        else {
            return Err(Refused::Malformed("no message container".to_string()));
        };
        let posted = PostedNotice {
            connection: key.clone(),
            channel,
            ts,
        };
        let slack_user = payload.user.id;
        let Some(user) = users
            .user_at("slack", &slack_user)
            .await
            .map_err(Refused::Directory)?
        else {
            let unlinked = "Your Slack account is not linked to a Moatless user, so you \
                            cannot answer Action requests here.";
            if let Err(error) = connection
                .api
                .post_ephemeral(&posted.channel, thread_ts.as_deref(), &slack_user, unlinked)
                .await
            {
                tracing::warn!(%error, "Could not tell an unlinked Slack user why their click did nothing");
            }
            return Ok(Received::Unlinked);
        };
        Ok(Received::Click(Box::new(Click {
            user,
            slack_user,
            task_id: value.task_id,
            request_id,
            shown_hash: value.hash,
            approve,
            posted,
            thread_ts,
        })))
    }

    fn connection(&self, key: &str) -> Result<&Connection, AdapterError> {
        self.connections.get(key).ok_or_else(|| {
            SharedAdapterError::AdapterNotConfigured(format!("slack connection '{key}'")).into()
        })
    }

    fn task_url(&self, notice: &ActionNotice) -> Option<String> {
        (!self.frontend_url.is_empty())
            .then(|| format!("{}/tasks/{}", self.frontend_url, notice.requester_task_id))
    }
}

#[cfg(test)]
#[path = "approvals_tests.rs"]
mod tests;
