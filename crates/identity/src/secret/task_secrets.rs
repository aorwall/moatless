//! Task secrets: values a person gives one Task for `moat secret run`.
//!
//! One reaches only the child process `moat secret run` spawns, and is
//! deleted once its [`SecretLifetime`] ends or its Task settles, closes or is
//! deleted.
//!
//! A task secret never answers user or global resolution: [`super::dao`]
//! reads and lists leave `scope = 'task'` rows out.

use std::collections::BTreeSet;
use std::sync::Arc;

use sqlx::PgConnection;

use super::error::SecretError;
use super::models::EncryptedSecretValue;
use super::schemas::TaskSecretMetadata;
use super::service::SecretCipher;
use super::task_dao::{self, PgTaskSecretDao, TaskSecretInsert, TaskSecretRow, TaskSecretUse};
use super::write_checks::{refuse_nul_value, refuse_proxied_credential_value};
use moatless_core::secret_keys::{is_reserved_key, is_valid_secret_key};
use moatless_types::secret::{SecretKind, SecretLifetime};

/// Why a Task's secrets are removed outside a use. Each is the `result` of
/// the `delete` audit row it writes; a use writes `used`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskSecretRemoval {
    /// The Turn ended: removes the `turn` secrets it first used.
    TurnEnded(i32),
    /// Every follower settled the Task, or nobody follows it and the reaper
    /// settled it.
    Settled,
    Closed,
}

impl TaskSecretRemoval {
    fn reason(self) -> &'static str {
        match self {
            Self::TurnEnded(_) => "turn_ended",
            Self::Settled => "settled",
            Self::Closed => "closed",
        }
    }
}

/// Delete `task_id`'s secrets that `removal` ends, on the caller's
/// transaction, so they go with the write that ended them. Returns how many
/// went.
pub async fn remove_task_secrets(
    conn: &mut PgConnection,
    task_id: &str,
    removal: TaskSecretRemoval,
) -> Result<u64, sqlx::Error> {
    let turn = match removal {
        TaskSecretRemoval::TurnEnded(turn) => Some(turn),
        TaskSecretRemoval::Settled | TaskSecretRemoval::Closed => None,
    };
    task_dao::remove(conn, task_id, turn, removal.reason()).await
}

/// A value [`TaskSecrets::seal`] encrypted, for [`store_task_secret`] to write.
pub struct SealedTaskSecret {
    id: String,
    task_id: String,
    key: String,
    lifetime: SecretLifetime,
    value: EncryptedSecretValue,
    actor_id: String,
}

/// Store `sealed`, or return `false`, having changed nothing, when the Task
/// already holds its key and `replace` is not set.
///
/// The caller has checked that the actor may write the Task. `conn` is its
/// transaction, holding the Task open: a row stored after the close that
/// deletes a Task's secrets would outlive it.
pub async fn store_task_secret(
    conn: &mut PgConnection,
    sealed: &SealedTaskSecret,
    replace: bool,
) -> Result<bool, sqlx::Error> {
    let insert = TaskSecretInsert {
        id: &sealed.id,
        task_id: &sealed.task_id,
        key: &sealed.key,
        lifetime: sealed.lifetime.as_str(),
        value: &sealed.value,
        actor_id: &sealed.actor_id,
    };
    if replace {
        PgTaskSecretDao::replace(conn, insert).await?;
        return Ok(true);
    }
    Ok(PgTaskSecretDao::create(conn, insert).await?.is_some())
}

/// Seals, lists and hands out task secrets.
pub struct TaskSecrets {
    secrets: PgTaskSecretDao,
    cipher: Option<Arc<dyn SecretCipher>>,
}

impl TaskSecrets {
    pub(crate) fn new(secrets: PgTaskSecretDao, cipher: Option<Arc<dyn SecretCipher>>) -> Self {
        Self { secrets, cipher }
    }

    /// `value` encrypted to be stored as `key` on `task_id`, or why no task
    /// secret may hold it. Writes nothing.
    pub fn seal(
        &self,
        task_id: &str,
        actor_id: &str,
        key: &str,
        value: &str,
        lifetime: SecretLifetime,
    ) -> Result<SealedTaskSecret, SecretError> {
        let id = uuid::Uuid::new_v4().to_string();
        let value = self.checked(&id, key, value)?;
        Ok(SealedTaskSecret {
            id,
            task_id: task_id.to_string(),
            key: key.to_string(),
            lifetime,
            value,
            actor_id: actor_id.to_string(),
        })
    }

    /// `value` encrypted for the row `id`, or why no task secret may hold it
    /// as `key`.
    fn checked(
        &self,
        id: &str,
        key: &str,
        value: &str,
    ) -> Result<EncryptedSecretValue, SecretError> {
        if !is_valid_secret_key(key) {
            return Err(SecretError::BadRequest(format!(
                "secret key must match ^[A-Z_][A-Z0-9_]*$: {key}"
            )));
        }
        if is_reserved_key(key) {
            return Err(SecretError::BadRequest(format!(
                "reserved runtime key cannot be used as a sandbox secret: {key}"
            )));
        }
        if value.trim().is_empty() {
            return Err(SecretError::BadRequest("The secret is empty.".to_string()));
        }
        refuse_nul_value(key, Some(value))?;
        refuse_proxied_credential_value(SecretKind::Env, key, Some(value))?;
        let cipher = self
            .cipher
            .as_ref()
            .ok_or(SecretError::EncryptionNotConfigured)?;
        cipher.encrypt(id, value)
    }

    /// `task_id`'s secrets, by key, without their values.
    pub async fn list(&self, task_id: &str) -> Result<Vec<TaskSecretMetadata>, SecretError> {
        self.secrets
            .list(task_id)
            .await?
            .into_iter()
            .map(metadata)
            .collect()
    }

    /// The values of `keys` on `task_id`, for one `moat secret run` by
    /// `actor_id` during `turn`, the Turn in flight.
    ///
    /// Records the use, and deletes a `once` secret, and a `turn` secret when
    /// no Turn is in flight, in the same transaction. Returns `NotFound`
    /// naming every missing key, having recorded nothing.
    pub async fn take(
        &self,
        task_id: &str,
        actor_id: &str,
        keys: &[String],
        turn: Option<i32>,
    ) -> Result<Vec<(String, String)>, SecretError> {
        let keys: Vec<String> = keys
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if keys.is_empty() {
            return Err(SecretError::BadRequest(
                "Name at least one key.".to_string(),
            ));
        }
        let cipher = self
            .cipher
            .as_ref()
            .ok_or(SecretError::EncryptionNotConfigured)?;
        let deletes: &[&str] = if turn.is_some() {
            &[SecretLifetime::Once.as_str()]
        } else {
            &[SecretLifetime::Once.as_str(), SecretLifetime::Turn.as_str()]
        };
        self.secrets
            .take(
                TaskSecretUse {
                    task_id,
                    keys: &keys,
                    turn,
                    actor_id,
                    deletes,
                },
                |row| Ok::<_, SecretError>((row.record.key.clone(), cipher.decrypt(&row.record)?)),
            )
            .await?
            .map_err(|missing| not_on_task(&missing))
    }
}

/// The 404 `moat secret run` prints for keys the task has no secret of.
fn not_on_task(missing: &[String]) -> SecretError {
    SecretError::NotFound(format!(
        "No task secret {} on this task; ask for it with `moat secret request`",
        missing.join(", ")
    ))
}

fn metadata(row: TaskSecretRow) -> Result<TaskSecretMetadata, SecretError> {
    Ok(TaskSecretMetadata {
        lifetime: SecretLifetime::try_from(row.lifetime.as_str()).map_err(SecretError::Internal)?,
        key: row.record.key,
        uses: row.uses,
        first_used_turn: row.first_used_turn,
        updated_at: row.record.updated_at.to_rfc3339(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pool never connects, so only a refusal before the store passes.
    #[tokio::test]
    async fn a_value_with_a_nul_byte_is_refused() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://postgres:postgres@127.0.0.1:1/postgres")
            .unwrap();
        let secrets = TaskSecrets::new(PgTaskSecretDao(pool), None);

        let sealed = secrets.seal("t1", "u1", "PLAIN", "a\0b", SecretLifetime::Turn);

        assert!(matches!(sealed, Err(SecretError::BadRequest(_))));
    }

    #[test]
    fn a_missing_key_reads_as_not_on_this_task() {
        let SecretError::NotFound(message) =
            not_on_task(&["TASK_SECRET_PROBE".to_string(), "OTHER".to_string()])
        else {
            panic!("not a 404");
        };
        assert_eq!(
            message,
            "No task secret TASK_SECRET_PROBE, OTHER on this task; ask for it with \
             `moat secret request`"
        );
    }
}
