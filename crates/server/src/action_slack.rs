//! Action requests in Slack, for Actions whose Helm `approvedBy.slack` names a
//! channel.
//!
//! Holds the notifier `Actions` posts through, and the interactivity endpoint
//! whose clicks answer through [`Actions::answer`] as the clicker's linked
//! Moatless user, exactly as T3's card does.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use moatless_adapter_slack::approvals::{ApprovalCards, Click, Received, Refused};
use moatless_core::config::Config;
use moatless_core::error::causal_chain;
use moatless_identity::ports::UserDirectory;
use moatless_tasks::action::catalog::ActionCatalog;
use moatless_tasks::action::error::ActionError;
use moatless_tasks::action::ports::{ActionNotifier, NotifyError};
use moatless_tasks::action::service::{ActionAnswer, Actions};
use moatless_tasks::action::spec::SlackApprovals;
use moatless_types::access_control::ScopeContext;
use moatless_types::action_notice::{ActionNotice, PostedNotice};

/// Helm's `actions`, checked, with the Slack connections they post through.
#[derive(Default)]
pub struct ActionSetup {
    pub catalog: Arc<ActionCatalog>,
    /// `None` when no Action names `approvedBy.slack`.
    pub slack: Option<Arc<ApprovalCards>>,
}

impl ActionSetup {
    /// Read and check Helm's `actions`. An `approvedBy.slack.connection` that
    /// names no Slack connection fails it, like any bad definition.
    pub fn from_config(config: &Config) -> Result<Self, String> {
        let catalog = ActionCatalog::from_declared(&config.declared_actions)?;
        let wanted: BTreeSet<&str> = catalog
            .iter()
            .filter_map(|spec| spec.approved_by.slack.as_ref())
            .map(|slack| slack.connection.as_str())
            .collect();
        let slack = if wanted.is_empty() {
            None
        } else {
            let cards = ApprovalCards::from_declared(
                &config.connections,
                wanted,
                config.http.slack,
                &config.auth.frontend_url,
            )
            .map_err(|e| format!("`approvedBy.slack.connection`: {e}"))?;
            Some(Arc::new(cards))
        };
        Ok(Self {
            catalog: Arc::new(catalog),
            slack,
        })
    }
}

/// [`ActionNotifier`] over the Slack cards.
pub(crate) struct SlackNotifier(pub Arc<ApprovalCards>);

#[async_trait]
impl ActionNotifier for SlackNotifier {
    async fn post(
        &self,
        to: &SlackApprovals,
        notice: &ActionNotice,
    ) -> Result<PostedNotice, NotifyError> {
        self.0
            .post(&to.connection, &to.channel, notice)
            .await
            .map_err(|e| NotifyError {
                message: causal_chain(&e),
            })
    }

    async fn update(
        &self,
        posted: &PostedNotice,
        notice: &ActionNotice,
    ) -> Result<(), NotifyError> {
        self.0
            .update(posted, notice)
            .await
            .map_err(|e| NotifyError {
                message: causal_chain(&e),
            })
    }
}

/// What the interactivity endpoint reads clicks with and answers through.
pub struct SlackAnswers {
    pub cards: Arc<ApprovalCards>,
    pub actions: Arc<Actions>,
    pub users: Arc<UserDirectory>,
}

/// Slack's interactivity Request URL. Answers `200` to every signed request
/// it could read: Slack shows the clicker any other status as a failure.
#[utoipa::path(
    post,
    path = "/api/v1/adapters/slack/interactions",
    tag = "adapters",
    request_body(content = String, content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 200, description = "Read; a click is answered after this returns"),
        (status = 400, description = "Signed, but not a payload Slack sends"),
        (status = 401, description = "Not signed by a Slack app Actions post through"),
        (status = 403, description = "From another Slack workspace"),
        (status = 404, description = "No Action posts to Slack")
    )
)]
pub async fn slack_interactions(
    State(answers): State<Option<Arc<SlackAnswers>>>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let Some(answers) = answers else {
        return StatusCode::NOT_FOUND;
    };
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    };
    let received = answers
        .cards
        .receive(
            answers.users.as_ref(),
            header("x-slack-request-timestamp"),
            header("x-slack-signature"),
            &body,
        )
        .await;
    match received {
        Ok(Received::Click(click)) => {
            // Acked first: Slack shows an error past 3 seconds and never
            // retries a click, while a Decline also wakes the requesting Task.
            let answering = Arc::clone(&answers);
            answers
                .actions
                .track(async move { answering.answer(&click).await });
            StatusCode::OK
        }
        Ok(Received::Unlinked | Received::Ignored) => StatusCode::OK,
        Err(refused) => {
            tracing::warn!(error = %causal_chain(&refused), "Slack interaction refused");
            match refused {
                Refused::Unsigned => StatusCode::UNAUTHORIZED,
                Refused::OtherWorkspace => StatusCode::FORBIDDEN,
                Refused::Malformed(_) => StatusCode::BAD_REQUEST,
                Refused::Directory(_) => StatusCode::INTERNAL_SERVER_ERROR,
            }
        }
    }
}

impl SlackAnswers {
    /// Answer `click` as its linked user, and tell them alone when it was
    /// refused.
    async fn answer(&self, click: &Click) {
        // Never an admin scope: a Slack click reads the Task only as far as the
        // person's own access reaches, so an admin flag cannot widen it.
        let viewer = ScopeContext::user(click.user.id.to_string());
        let answered = self
            .actions
            .answer(
                &viewer,
                &click.user.login,
                &click.task_id,
                ActionAnswer {
                    request_id: click.request_id,
                    shown_hash: &click.shown_hash,
                    approve: click.approve,
                    surface: "slack",
                    posted: Some(&click.posted),
                },
            )
            .await;
        let Err(error) = answered else {
            return;
        };
        let (text, stale) = refusal(&error);
        if stale {
            self.actions.refresh_notice(click.request_id).await;
        }
        if let Err(error) = self.cards.tell(click, &text).await {
            tracing::warn!(%error, request_id = %click.request_id, "Could not tell a Slack approver why their answer was refused");
        }
    }
}

/// What to tell a clicker whose answer was refused, and whether the message
/// they clicked shows a state the request has left.
fn refusal(error: &ActionError) -> (String, bool) {
    match error {
        ActionError::AlreadyAnswered | ActionError::Conflict(_) => (error.to_string(), true),
        ActionError::TaskNotFound(_)
        | ActionError::RequestNotFound(_)
        | ActionError::NotFound(_)
        | ActionError::Forbidden(_)
        | ActionError::Busy(_)
        | ActionError::BadRequest(_)
        | ActionError::DryRunFailed(_) => (error.to_string(), false),
        ActionError::Executor(_) | ActionError::Store(_) | ActionError::Db(_) => {
            tracing::warn!(error = %causal_chain(error), "A Slack answer to an Action request failed");
            (
                "Your answer could not be recorded; try again.".to_string(),
                false,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_answer_names_why_and_only_a_stale_one_rewrites_the_message() {
        let (text, stale) = refusal(&ActionError::AlreadyAnswered);
        assert!(stale);
        assert!(text.contains("already answered"));
        let (text, stale) = refusal(&ActionError::Forbidden("Only a member of `x`".into()));
        assert!(!stale);
        assert!(text.contains("Only a member"));
        let (text, stale) = refusal(&ActionError::Db(sqlx::Error::PoolTimedOut));
        assert!(!stale);
        assert!(
            !text.contains("pool"),
            "an internal failure is not shown: {text}"
        );
    }
}
