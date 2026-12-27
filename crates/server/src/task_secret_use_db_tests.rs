//! Stored secrets against the real store: what a sandbox's environment gets,
//! and what `moat secret run` reads.

use moatless_core::config::Config;
use moatless_core::sandbox_jwt::generate_user_auth_token;
use moatless_identity::secret::service::SecretWriter;
use moatless_identity::secret::task_secrets::store_task_secret;
use moatless_ports::sandbox::SandboxError;
use moatless_tasks::task::test_support as tasks;
use moatless_types::access_control::ScopeContext;
use moatless_types::secret::SecretLifetime;
use sandbox_proto::GetCredentialsRequest;
use sandbox_proto::backend_sandbox_service_server::BackendSandboxService;
use sandbox_proto::client::{SandboxClient, SandboxConnector};
use serde_json::json;
use sqlx::PgPool;
use tonic::Request;

use super::*;
use crate::compose::Ports;
use crate::sandbox::grpc_server::SandboxAuthorizer;

const TOKEN_SECRET: &str = "test-secret";

struct UnusedConnector;

#[async_trait::async_trait]
impl SandboxConnector for UnusedConnector {
    async fn sandbox_client(&self, _: &str) -> Result<SandboxClient, SandboxError> {
        panic!("reading secrets calls no sandbox")
    }
}

/// `founding` with its sandbox, `joined` in the same one, and `elsewhere` in
/// none of them; `owner` stored `BASH_ENV` and an admin stored `SHARED`.
async fn seeded(pool: &PgPool) -> Ports {
    for task_id in ["founding", "joined", "elsewhere"] {
        tasks::seed_task(pool, &tasks::make_task_row(task_id, "owner"))
            .await
            .expect("task");
    }
    sqlx::query(
        "INSERT INTO sandboxes (sandbox_id, workspace_id, owner_user_id, run_as_user_id,
             agent_profile)
         VALUES ('founding', 'ws-1', 'owner', 'owner', 'claude-code')
         ON CONFLICT (sandbox_id) DO UPDATE SET owner_user_id = 'owner',
             run_as_user_id = 'owner', workspace_id = 'ws-1'",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE tasks SET sandbox_id = 'founding' WHERE task_id IN ('founding', 'joined')")
        .execute(pool)
        .await
        .unwrap();
    let ports = crate::compose::compose(pool.clone(), &Config::test_minimal(), None);
    for (scope, key, writer, ctx) in [
        (
            "user",
            "BASH_ENV",
            SecretWriter::Agent,
            ScopeContext::user("owner"),
        ),
        (
            "global",
            "SHARED",
            SecretWriter::Person,
            ScopeContext::admin("admin"),
        ),
    ] {
        let req =
            json!({"scope": scope, "key": key, "kind": "env", "value": format!("stored-{key}")});
        ports
            .secrets
            .put_secret(
                &ctx,
                &ctx.user_id,
                writer,
                serde_json::from_value(req).unwrap(),
            )
            .await
            .expect("stored secret");
    }
    ports
}

fn access(ports: &Ports) -> TaskSecretAccess {
    TaskSecretAccess::new(
        Arc::new(SandboxCallers::new(
            ports.sandbox_graph.sandbox_ingress(),
            ports.sandbox_graph.token_generations(),
            Some(TOKEN_SECRET.into()),
        )),
        ports.task_secrets.clone(),
        StoredSecretAccess::new(
            ports.secrets.clone(),
            ports.workspace_resolver.clone(),
            Default::default(),
            None,
        ),
        ports.task_turns.clone(),
        ports.task_reader.clone(),
    )
}

/// `keys` as `moat secret run` in `task_id` reads them, with the sandbox's
/// token.
async fn run(
    ports: &Ports,
    task_id: &str,
    keys: &[&str],
) -> Result<BTreeMap<String, String>, Refusal> {
    let token =
        generate_user_auth_token("owner", "owner", "founding", 0, &TOKEN_SECRET.into(), 600)
            .unwrap();
    let keys: Vec<String> = keys.iter().map(|key| (*key).to_string()).collect();
    access(ports)
        .take(Some(&token), task_id, &keys)
        .await
        .map(|found| found.values)
}

/// `BASH_ENV` in the environment would run a later Task's shell through the
/// file an agent named.
#[sqlx::test]
async fn a_stored_secret_never_reaches_the_sandbox_environment(pool: PgPool) {
    let ports = seeded(&pool).await;
    let mut service = crate::compose::infrastructure::grpc_service(
        &Config::test_minimal(),
        &ports,
        crate::compose::infrastructure::init_event_publisher(&pool),
        None,
        None,
        Arc::new(UnusedConnector),
    );
    service.authorizer = SandboxAuthorizer::dev_unauthenticated(None, None);

    let environment = service
        .get_credentials(Request::new(GetCredentialsRequest {
            task_id: "founding".to_string(),
        }))
        .await
        .expect("credentials")
        .into_inner()
        .credentials;

    for (key, value) in &environment {
        assert!(!["BASH_ENV", "SHARED"].contains(&key.as_str()), "{key}");
        assert!(!value.starts_with("stored-"), "{key}");
    }
    let named = run(&ports, "founding", &["BASH_ENV", "SHARED"])
        .await
        .unwrap();
    assert_eq!(named["BASH_ENV"], "stored-BASH_ENV");
    assert_eq!(named["SHARED"], "stored-SHARED");
}

#[sqlx::test]
async fn a_joined_task_reads_stored_secrets_but_no_task_secret(pool: PgPool) {
    let ports = seeded(&pool).await;
    let sealed = ports
        .task_secrets
        .seal("joined", "owner", "ONE_OFF", "v", SecretLifetime::Task)
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    store_task_secret(&mut conn, &sealed, true).await.unwrap();

    let stored = run(&ports, "joined", &["SHARED"]).await.unwrap();
    assert_eq!(stored["SHARED"], "stored-SHARED");
    for (task_id, key) in [("joined", "ONE_OFF"), ("elsewhere", "SHARED")] {
        let (status, _) = run(&ports, task_id, &[key]).await.unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN, "{task_id} {key}");
    }
}
