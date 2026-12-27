//! PostgreSQL tests that a notice is queued and its Task woken, from the two
//! places that send one through [`send_notice`].

use std::sync::{Arc, Mutex};

use sqlx::PgPool;

use super::*;
use crate::artifact::dao::{ArtifactDao, PgArtifactDao};
use crate::artifact::models::DataAccess;
use crate::artifact::operations::Artifacts;
use crate::artifact::page_token;
use crate::artifact::records::write_from_page;
use crate::artifact::test_support::no_bucket;
use crate::collection::dao::PgRecordDao;
use crate::collection::test_support::records;
use crate::message::send::SelfEchoGuard;
use crate::record_access::StoredLabel;
use crate::secret_request::service::{Answer, NewSecretRequest, SecretRequests};
use crate::task::test_support::{make_task_row, seed_task};
use moatless_types::secret::SecretScope;

const OWNER: &str = "user-1";
const TASK: &str = "task-1";
const SIGNING_KEY: &str = "page-key";

struct NoEcho;

impl SelfEchoGuard for NoEcho {
    fn sent_recently(&self, _task_id: &str, _ext_id: &str) -> bool {
        false
    }
    fn candidate_ids(&self, _adapter: Option<&str>, ext_id: &str) -> Vec<String> {
        vec![ext_id.to_string()]
    }
}

/// Records each wake with how many Messages the Task had waiting at the time.
struct RecordingWaker {
    pool: PgPool,
    woken: Mutex<Vec<(String, i64)>>,
}

#[async_trait::async_trait]
impl SandboxWaker for RecordingWaker {
    async fn wake(&self, task_id: &str) -> Result<(), String> {
        let waiting = waiting(&self.pool, task_id).await;
        let mut woken = self.woken.lock().unwrap();
        woken.push((task_id.to_string(), waiting));
        Ok(())
    }
}

impl RecordingWaker {
    fn woken(&self) -> Vec<(String, i64)> {
        self.woken.lock().unwrap().clone()
    }
}

async fn waiting(pool: &PgPool, task_id: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM task_inbox WHERE task_id = $1")
        .bind(task_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

struct Fixture {
    tasks: Arc<TaskCommands>,
    messages: Arc<MessageSendService>,
    waker: Arc<RecordingWaker>,
}

/// Services over `pool`, holding the open Task [`TASK`].
async fn fixture(pool: &PgPool) -> Fixture {
    let repo = moatless_workspaces::test_support::make_repository_row("repo-1", OWNER);
    moatless_workspaces::compose::seed_repository(pool, &repo)
        .await
        .unwrap();
    seed_task(pool, &make_task_row(TASK, OWNER)).await.unwrap();
    let tasks = Arc::new(crate::task::dao::store_over(pool));
    let messages = MessageSendService::new(
        Arc::new(crate::message::dao::PgMessageDao(pool.clone())),
        tasks.clone(),
        Arc::new(crate::task_turn::dao::PgTaskTurnDao(pool.clone())),
        moatless_core::file_storage::test_support::files_from(vec![]),
        Arc::new(NoEcho),
        crate::inbox::InboxService::new(pool.clone()),
        None,
    );
    Fixture {
        tasks: Arc::new(TaskCommands::new(tasks)),
        messages: Arc::new(messages),
        waker: Arc::new(RecordingWaker {
            pool: pool.clone(),
            woken: Mutex::default(),
        }),
    }
}

fn notice(event_id: &str) -> TaskNotice<'_> {
    TaskNotice {
        text: "Something happened",
        origin: ExternalOrigin {
            event_id: Some(event_id),
            adapter: Some("artifact"),
            ..ExternalOrigin::none()
        },
        sent_by: Some(OWNER),
        record_notice: None,
    }
}

#[sqlx::test]
async fn a_notice_is_stored_before_the_wake_and_a_redelivery_wakes_nothing(pool: PgPool) {
    let f = fixture(&pool).await;
    for _ in 0..2 {
        send_notice(&f.messages, f.waker.as_ref(), TASK, notice("event-1"))
            .await
            .unwrap();
    }
    assert_eq!(f.waker.woken(), [(TASK.to_string(), 1)]);
}

#[sqlx::test]
async fn a_closed_task_is_neither_told_nor_woken(pool: PgPool) {
    let f = fixture(&pool).await;
    sqlx::query("UPDATE tasks SET status = 'closed' WHERE task_id = $1")
        .bind(TASK)
        .execute(&pool)
        .await
        .unwrap();

    let from_adapter = notice("event-1");
    let internal = TaskNotice {
        origin: ExternalOrigin::none(),
        ..notice("event-2")
    };

    let dropped = send_notice(&f.messages, f.waker.as_ref(), TASK, from_adapter).await;
    let refused = send_notice(&f.messages, f.waker.as_ref(), TASK, internal).await;

    assert!(dropped.is_ok());
    assert!(refused.is_err());
    assert_eq!(f.waker.woken(), []);
    assert_eq!(waiting(&pool, TASK).await, 0);
}

#[sqlx::test]
async fn an_answered_secret_request_wakes_the_task(pool: PgPool) {
    let f = fixture(&pool).await;
    let requests = SecretRequests::new(
        pool.clone(),
        f.tasks.clone(),
        moatless_identity::compose::secret_service(pool.clone(), None),
        moatless_identity::compose::task_secrets(pool.clone(), None),
        f.messages.clone(),
        f.waker.clone(),
    );
    let owner = ScopeContext::user(OWNER);
    let ask = NewSecretRequest {
        key: "API_KEY".to_string(),
        scope: SecretScope::Task,
        kind: None,
        lifetime: None,
        label: None,
        reason: String::new(),
    };
    requests.request(&owner, TASK, ask).await.unwrap();
    assert_eq!(f.waker.woken(), [], "the agent is asking, not waiting");
    let activity_id = sqlx::query_scalar(
        "SELECT activity_id FROM conversation_activities WHERE kind = 'secret_requested'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    requests
        .answer(&owner, "alice", TASK, activity_id, Answer::Decline)
        .await
        .unwrap();

    assert_eq!(f.waker.woken(), [(TASK.to_string(), 1)]);
}

#[sqlx::test]
async fn a_record_saved_on_a_page_wakes_the_task(pool: PgPool) {
    let f = fixture(&pool).await;
    let store = PgArtifactDao(pool.clone());
    let label = StoredLabel::unresolved();
    store
        .reserve_version("art-1", TASK, "report", "Report", OWNER, &label)
        .await
        .unwrap()
        .expect("reserved");
    let access = DataAccess {
        accepts_data: true,
        notify_on_data: true,
        ..DataAccess::default()
    };
    store
        .commit_version("art-1", 1, "Report", &access, None, None)
        .await
        .unwrap()
        .expect("published");
    let artifacts = Artifacts::new(
        Arc::new(store),
        None,
        no_bucket(),
        "https://moatless.example",
        Some(SIGNING_KEY.to_string()),
        Arc::new(records(PgRecordDao(pool.clone()))),
    );
    let token = page_token::mint(SIGNING_KEY, OWNER, false, "alice", "art-1").unwrap();

    write_from_page(
        &f.tasks,
        &artifacts,
        &f.messages,
        f.waker.as_ref(),
        &token,
        br#"{"op": "save", "key": "vote", "data": {"choice": "a"}}"#,
    )
    .await
    .unwrap();

    assert_eq!(f.waker.woken(), [(TASK.to_string(), 1)]);
}
