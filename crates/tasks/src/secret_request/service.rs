//! Asking for a secret, answering the request, and saving a key a person
//! pasted while writing to the Task.

use std::sync::Arc;

use moatless_core::db::DbPool;
use moatless_core::secret_keys::{
    ANTHROPIC_API_KEY, ANTHROPIC_AUTH_TOKEN, ANTHROPIC_BASE_URL, CLAUDE_CODE_OAUTH_TOKEN,
    CODEX_AUTH_JSON, GITHUB_TOKEN, GITLAB_TOKEN, OPENAI_API_KEY, OPENAI_BASE_URL,
    is_forgejo_credential_key, is_model_credential_key, is_reserved_key, is_valid_secret_key,
};
use moatless_identity::secret::error::SecretError;
use moatless_identity::secret::schemas::PutSecretRequest;
use moatless_identity::secret::service::{SecretService, SecretWriter};
use moatless_identity::secret::task_secrets::{TaskSecrets, store_task_secret};
use moatless_ports::sandbox::SandboxWaker;
use moatless_types::access_control::{Scope, ScopeContext};
use moatless_types::activity::{SecretRequestAnswered, SecretRequestOutcome, SecretRequested};
use moatless_types::credential_key::{GH_TOKEN, GIT_TOKEN};
use moatless_types::secret::{SecretKind, SecretLifetime, SecretScope};
use moatless_types::task::{ExternalOrigin, Task, TaskStatus};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::dao;
use super::error::SecretRequestError;
use crate::message::send::MessageSendService;
use crate::message::service::{TaskNotice, send_notice};
use crate::task::operations::TaskCommands;

const MAX_LABEL_CHARS: usize = 120;
const MAX_REASON_CHARS: usize = 1000;

/// What an agent asks for. The value is never part of it.
#[derive(Debug, Clone)]
pub struct NewSecretRequest {
    pub key: String,
    pub scope: SecretScope,
    /// A user or global request's kind, `env` when absent.
    pub kind: Option<SecretKind>,
    /// A task request's lifetime, `turn` when absent; refused on any other.
    pub lifetime: Option<SecretLifetime>,
    /// The card's heading; the key when absent.
    pub label: Option<String>,
    pub reason: String,
}

/// A person's answer to a request.
pub enum Answer {
    Save {
        value: String,
        /// The person ticked "Save to my secrets": the value is saved as a
        /// user secret of theirs instead of where the request asked.
        save_to_user: bool,
        /// The lifetime the person chose for a task request, over the one the
        /// agent asked for; refused with `save_to_user` or on another scope.
        lifetime: Option<SecretLifetime>,
    },
    Decline,
}

impl std::fmt::Debug for Answer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Save {
                save_to_user,
                lifetime,
                ..
            } => f
                .debug_struct("Save")
                .field("value", &"[REDACTED]")
                .field("save_to_user", save_to_user)
                .field("lifetime", lifetime)
                .finish(),
            Self::Decline => f.write_str("Decline"),
        }
    }
}

/// A key a person pasted in the composer, to keep out of the message.
/// Never logged: no `Debug`.
pub struct PastedSecret {
    pub key: String,
    pub value: String,
    pub lifetime: SecretLifetime,
    /// The person chose to replace the value the Task holds under `key`.
    pub replace: bool,
}

/// Where an answer saved the value, as the agent is told it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SavedTo {
    Task(SecretLifetime),
    /// The answerer's own user secrets, or the deployment's.
    Scope(Scope),
}

/// Secret requests over the Task, secret and message stores they write.
pub struct SecretRequests {
    db: DbPool,
    tasks: Arc<TaskCommands>,
    secrets: Arc<SecretService>,
    task_secrets: Arc<TaskSecrets>,
    messages: Arc<MessageSendService>,
    waker: Arc<dyn SandboxWaker>,
}

impl SecretRequests {
    pub fn new(
        db: DbPool,
        tasks: Arc<TaskCommands>,
        secrets: Arc<SecretService>,
        task_secrets: Arc<TaskSecrets>,
        messages: Arc<MessageSendService>,
        waker: Arc<dyn SandboxWaker>,
    ) -> Self {
        Self {
            db,
            tasks,
            secrets,
            task_secrets,
            messages,
            waker,
        }
    }

    /// Ask for a secret on `task_id` as `ctx`, who must be able to change the
    /// Task. The card shows in the thread until someone answers it.
    pub async fn request(
        &self,
        ctx: &ScopeContext,
        task_id: &str,
        req: NewSecretRequest,
    ) -> Result<SecretRequested, SecretRequestError> {
        self.writable_task(ctx, task_id).await?;
        let asked = asked(req, ctx).map_err(SecretRequestError::BadRequest)?;
        dao::create(&self.db, task_id, &asked).await?;
        Ok(asked)
    }

    /// Answer the request whose activity is `activity_id`, as `viewer`.
    ///
    /// A saved value is written before the answer is recorded, so a failed
    /// write leaves the request open to try again rather than marked saved.
    pub async fn answer(
        &self,
        viewer: &ScopeContext,
        login: &str,
        task_id: &str,
        activity_id: Uuid,
        answer: Answer,
    ) -> Result<(), SecretRequestError> {
        self.writable_task(viewer, task_id).await?;
        let (asked, answered) = dao::find(&self.db, task_id, activity_id)
            .await?
            .ok_or_else(|| SecretRequestError::NotFound(activity_id.to_string()))?;
        if answered {
            return Err(SecretRequestError::AlreadyAnswered);
        }
        let (outcome, saved_to) = match answer {
            Answer::Save {
                value,
                save_to_user,
                lifetime,
            } => {
                let saved_to = saved_to(&asked, save_to_user, lifetime)?;
                may_answer(viewer, &asked, saved_to).map_err(SecretRequestError::Forbidden)?;
                self.save(viewer, task_id, &asked, value, saved_to).await?;
                (SecretRequestOutcome::Saved, Some(saved_to))
            }
            Answer::Decline => (SecretRequestOutcome::Declined, None),
        };
        let answered = SecretRequestAnswered {
            request_id: asked.request_id.clone(),
            outcome,
            answered_by: viewer.user_id.clone(),
            answered_by_login: login.to_string(),
        };
        if !dao::record_answer(&self.db, task_id, &answered).await? {
            return Err(SecretRequestError::AlreadyAnswered);
        }
        self.notify(task_id, &asked, &answered, saved_to).await;
        Ok(())
    }

    /// Save `pasted` as a task secret of `task_id`, as `viewer`.
    ///
    /// Tells the agent nothing: the message the person is writing names the
    /// key. A key the Task already holds is [`SecretRequestError::KeyTaken`]
    /// unless `pasted.replace`.
    pub async fn save_pasted(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        pasted: PastedSecret,
    ) -> Result<(), SecretRequestError> {
        let task = self.writable_task(viewer, task_id).await?;
        may_paste(&task, &pasted.key).map_err(SecretRequestError::BadRequest)?;
        let PastedSecret {
            key,
            value,
            lifetime,
            replace,
        } = pasted;
        if self
            .store(viewer, task_id, &key, &value, lifetime, replace)
            .await?
        {
            Ok(())
        } else {
            Err(SecretRequestError::KeyTaken(key))
        }
    }

    /// Saves `value` on the Task while it is held open. Returns `false`, having
    /// changed nothing, when the Task holds `key` and `replace` is not set.
    async fn store(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        key: &str,
        value: &str,
        lifetime: SecretLifetime,
        replace: bool,
    ) -> Result<bool, SecretRequestError> {
        let sealed = self
            .task_secrets
            .seal(task_id, &viewer.user_id, key, value, lifetime)
            .map_err(store_error)?;
        let mut tx = self.open_task(task_id).await?;
        let stored = store_task_secret(&mut tx, &sealed, replace).await?;
        tx.commit().await?;
        Ok(stored)
    }

    /// A transaction to save a task secret in, which keeps `task_id` open
    /// until it ends.
    async fn open_task(
        &self,
        task_id: &str,
    ) -> Result<Transaction<'static, Postgres>, SecretRequestError> {
        let mut tx = self.db.begin().await?;
        match dao::hold_open(&mut tx, task_id).await? {
            Some(true) => Ok(tx),
            Some(false) => Err(SecretRequestError::TaskClosed),
            None => Err(SecretRequestError::TaskNotFound(task_id.to_string())),
        }
    }

    /// `task_id`, which `ctx` can change and which is not closed.
    async fn writable_task(
        &self,
        ctx: &ScopeContext,
        task_id: &str,
    ) -> Result<Task, SecretRequestError> {
        let task = self
            .tasks
            .find_by_id(task_id, ctx)
            .await?
            .ok_or_else(|| SecretRequestError::TaskNotFound(task_id.to_string()))?;
        if !ctx.can_write(&task.scoped_resource(), Some(task.visibility)) {
            return Err(SecretRequestError::Forbidden(
                "Only someone who can change this thread can ask for, answer or save its secrets."
                    .to_string(),
            ));
        }
        if task.status == TaskStatus::Closed {
            return Err(SecretRequestError::TaskClosed);
        }
        Ok(task)
    }

    /// Writes the answer's value where `saved_to` says.
    async fn save(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        asked: &SecretRequested,
        value: String,
        saved_to: SavedTo,
    ) -> Result<(), SecretRequestError> {
        if value.trim().is_empty() {
            return Err(SecretRequestError::BadRequest(
                "The secret is empty.".to_string(),
            ));
        }
        let saved = match saved_to {
            SavedTo::Task(lifetime) => {
                self.store(viewer, task_id, &asked.key, &value, lifetime, true)
                    .await?;
                return Ok(());
            }
            SavedTo::Scope(scope) => {
                let req = PutSecretRequest {
                    scope: Some(scope),
                    key: asked.key.clone(),
                    kind: asked.kind,
                    provider: None,
                    value: Some(value),
                    external_ref: None,
                    allowed_hosts: None,
                    allowed_methods: None,
                    allowed_paths: None,
                };
                // The answer comes from a person's card, never a sandbox token.
                self.secrets
                    .put_secret(viewer, &viewer.user_id, SecretWriter::Person, req)
                    .await
                    .map(drop)
            }
        };
        saved.map_err(store_error)
    }

    /// Wake the Task with what happened. The answer stands when this fails:
    /// the card already shows it.
    async fn notify(
        &self,
        task_id: &str,
        asked: &SecretRequested,
        answered: &SecretRequestAnswered,
        saved_to: Option<SavedTo>,
    ) {
        let text = notice_text(asked, answered, saved_to);
        let event_id = format!("secret_request:{}", asked.request_id);
        let notice = TaskNotice {
            text: &text,
            origin: ExternalOrigin {
                event_id: Some(&event_id),
                author: Some(&answered.answered_by_login),
                ..ExternalOrigin::none()
            },
            sent_by: Some(&answered.answered_by),
            record_notice: None,
        };
        let sent = send_notice(&self.messages, self.waker.as_ref(), task_id, notice).await;
        if let Err(e) = sent {
            tracing::warn!(
                error = %e,
                task_id = %task_id,
                request_id = %asked.request_id,
                "Failed to tell the Task its secret request was answered"
            );
        }
    }
}

fn store_error(error: SecretError) -> SecretRequestError {
    match error {
        SecretError::Forbidden(message) => SecretRequestError::Forbidden(message),
        SecretError::BadRequest(message) => SecretRequestError::BadRequest(message),
        other => SecretRequestError::Store(other),
    }
}

/// Why a pasted value may not be saved as `key` on `task`. Quotes `key` only
/// once it is a valid name, so a value sent in its place is not echoed.
fn may_paste(task: &Task, key: &str) -> Result<(), String> {
    if !is_valid_secret_key(key) {
        return Err(
            "A secret's name may use only capital letters, digits and underscores, and may not \
             start with a digit."
                .to_string(),
        );
    }
    if is_reserved_key(key) {
        return Err(format!(
            "{key} is a name Moatless sets itself, so a secret cannot use it. Give the key \
             another name."
        ));
    }
    if !is_requestable_key(key) {
        return Err(format!(
            "{key} is a platform credential, which a thread cannot save: Moatless reaches \
             GitHub and the models through its own connections. Give any other key another name."
        ));
    }
    if task.sandbox_id() != task.task_id {
        return Err(
            "This thread runs in another thread's sandbox, which cannot use this thread's \
             secrets. Save the key in that thread instead."
                .to_string(),
        );
    }
    Ok(())
}

/// The request `req` describes, made by `ctx`, or why it may not be made.
fn asked(req: NewSecretRequest, ctx: &ScopeContext) -> Result<SecretRequested, String> {
    let key = req.key.trim().to_string();
    if !is_valid_secret_key(&key) {
        return Err(format!("secret key must match ^[A-Z_][A-Z0-9_]*$: {key}"));
    }
    if !is_requestable_key(&key) {
        return Err(format!(
            "{key} is a platform credential; set it with `moat secret set` or the provider's own sign-in"
        ));
    }
    let kind = match (req.scope, req.kind) {
        // `Some(Env)` too: a CLI from before task secrets always sends it.
        (SecretScope::Task, None | Some(SecretKind::Env)) => SecretKind::Env,
        (SecretScope::Task, Some(kind)) => {
            return Err(format!(
                "a task secret has no kind; ask for a user secret to get a {kind} secret"
            ));
        }
        (SecretScope::User | SecretScope::Global, kind) => kind.unwrap_or(SecretKind::Env),
    };
    if !matches!(kind, SecretKind::Env | SecretKind::RuntimeFile) {
        return Err(format!(
            "a request may ask only for an env or runtime_file secret, not {kind}"
        ));
    }
    let lifetime = match (req.scope, req.lifetime) {
        (SecretScope::Task, lifetime) => Some(lifetime.unwrap_or(SecretLifetime::Turn)),
        (SecretScope::User | SecretScope::Global, None) => None,
        (SecretScope::User | SecretScope::Global, Some(_)) => {
            return Err("a lifetime applies only to a task secret".to_string());
        }
    };
    let label = req
        .label
        .map(|label| label.trim().to_string())
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| key.clone());
    if label.chars().count() > MAX_LABEL_CHARS {
        return Err(format!("label is longer than {MAX_LABEL_CHARS} characters"));
    }
    let reason = req.reason.trim().to_string();
    if reason.chars().count() > MAX_REASON_CHARS {
        return Err(format!(
            "reason is longer than {MAX_REASON_CHARS} characters"
        ));
    }
    Ok(SecretRequested {
        request_id: Uuid::new_v4().to_string(),
        key,
        scope: req.scope,
        kind,
        lifetime,
        label,
        reason,
        requested_by: ctx.user_id.clone(),
        hosts: Vec::new(),
    })
}

/// Where an answer to `asked` saves, or why it may not be saved.
///
/// A request that named hosts predates task secrets; its value is refused
/// rather than saved as a plain secret the person meant to bind.
fn saved_to(
    asked: &SecretRequested,
    save_to_user: bool,
    lifetime: Option<SecretLifetime>,
) -> Result<SavedTo, SecretRequestError> {
    if !asked.hosts.is_empty() {
        return Err(SecretRequestError::BadRequest(
            "This request asked for a network secret, which a request can no longer save. \
             Ask the agent to request it again."
                .to_string(),
        ));
    }
    if lifetime.is_some() && (save_to_user || asked.scope != SecretScope::Task) {
        return Err(SecretRequestError::BadRequest(
            "A lifetime applies only to a value saved for this task.".to_string(),
        ));
    }
    if save_to_user {
        return Ok(SavedTo::Scope(Scope::User));
    }
    Ok(match asked.scope {
        SecretScope::Task => {
            SavedTo::Task(lifetime.or(asked.lifetime).unwrap_or(SecretLifetime::Turn))
        }
        SecretScope::User => SavedTo::Scope(Scope::User),
        SecretScope::Global => SavedTo::Scope(Scope::Global),
    })
}

/// Whether a person may be asked for `key`. Platform credentials are refused:
/// a misled agent that asks someone to replace `GITHUB_TOKEN` or a model key
/// swaps in an account it controls.
fn is_requestable_key(key: &str) -> bool {
    const PLATFORM_CREDENTIALS: &[&str] = &[
        GITHUB_TOKEN,
        GITLAB_TOKEN,
        GH_TOKEN,
        GIT_TOKEN,
        ANTHROPIC_API_KEY,
        ANTHROPIC_AUTH_TOKEN,
        ANTHROPIC_BASE_URL,
        CLAUDE_CODE_OAUTH_TOKEN,
        CODEX_AUTH_JSON,
        OPENAI_API_KEY,
        OPENAI_BASE_URL,
    ];
    !is_reserved_key(key) && !is_forgejo_credential_key(key) && !PLATFORM_CREDENTIALS.contains(&key)
}

/// Why `viewer` may not save the answer to `asked` where `saved_to` says.
/// Anyone who can change the Task may save to it, or to their own secrets.
/// A `user` request is the requester's alone: the Sandbox resolves user
/// secrets for its token's user, so anyone else's would never reach it.
fn may_answer(
    viewer: &ScopeContext,
    asked: &SecretRequested,
    saved_to: SavedTo,
) -> Result<(), String> {
    match (asked.scope, saved_to) {
        (_, SavedTo::Task(_)) | (SecretScope::Task, SavedTo::Scope(Scope::User)) => Ok(()),
        (SecretScope::User, _) if viewer.user_id != asked.requested_by => Err(
            "This request saves to the requester's own secrets, so only they can answer it."
                .to_string(),
        ),
        (_, SavedTo::Scope(Scope::Global)) if !viewer.is_admin => {
            Err("Only an admin can save a global secret.".to_string())
        }
        _ => Ok(()),
    }
}

fn notice_text(
    asked: &SecretRequested,
    answered: &SecretRequestAnswered,
    saved_to: Option<SavedTo>,
) -> String {
    let key = &asked.key;
    let login = &answered.answered_by_login;
    match (answered.outcome, saved_to) {
        (SecretRequestOutcome::Saved, Some(SavedTo::Task(lifetime))) => format!(
            "{login} saved `{key}` for this task. It is not in your environment: run a \
             command with it as `moat secret run {key} -- <command>`. It is deleted {rule}. \
             The value was never shown in the conversation; never print it.",
            rule = lifetime.deletion_rule(),
        ),
        (SecretRequestOutcome::Saved, Some(SavedTo::Scope(scope))) => {
            let usage = if is_model_credential_key(key) {
                "The model gateway uses it; no command can read it.".to_string()
            } else {
                format!(
                    "It is not in your environment: run a command with it as \
                     `moat secret run {key} -- <command>`."
                )
            };
            format!(
                "{login} saved the secret `{key}` to the {scope} secrets ({kind}). {usage} \
                 The value was never shown in the conversation; never print it.",
                kind = asked.kind,
            )
        }
        (SecretRequestOutcome::Saved, None) => {
            format!("{login} saved the secret `{key}`.")
        }
        (SecretRequestOutcome::Declined, _) => {
            format!("{login} declined the request for the secret `{key}`.")
        }
    }
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod service_tests;
