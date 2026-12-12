use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::Utc;
use hmac::{Hmac, KeyInit, Mac};
use moatless_adapter_model::test_support::ProviderStub;
use moatless_types::action_notice::NoticeState;
use moatless_types::store::StoreError;
use serde_json::json;
use sha2::Sha256;

use super::*;

const SECRET: &str = "the-main-signing-secret";
const REQUEST: &str = "6f0c3a0e-55c1-4f8e-9a52-1b1b7a0d2f10";

/// Slack user `U_ALICE` is Moatless user `alice`; nobody else is linked.
struct Links;

#[async_trait]
impl ProviderIdentityLink for Links {
    async fn user_at(
        &self,
        provider: &str,
        provider_user_id: &str,
    ) -> Result<Option<LinkedUser>, StoreError> {
        Ok(
            (provider == "slack" && provider_user_id == "U_ALICE").then(|| LinkedUser {
                id: Uuid::nil(),
                login: "alice".to_string(),
            }),
        )
    }
}

async fn stub() -> ProviderStub {
    ProviderStub::start(|_| json!({ "ok": true, "ts": "1700000000.000100" })).await
}

fn cards(stub: &ProviderStub) -> ApprovalCards {
    let connection = Connection {
        workspace: "T_ACME".to_string(),
        signing_secret: SECRET.to_string(),
        api: SlackApi::with_base_url("xoxb-test", stub.base_url()),
    };
    ApprovalCards {
        connections: BTreeMap::from([("slack-main".to_string(), connection)]),
        frontend_url: "https://moatless.example".to_string(),
    }
}

fn click_payload(user: &str, team: &str, action_id: &str) -> serde_json::Value {
    let value = json!({ "t": "req-1", "r": REQUEST, "h": "sha256:abc" }).to_string();
    json!({
        "type": "block_actions",
        "team": { "id": team, "domain": "acme" },
        "user": { "id": user, "username": "Alice Display Name", "name": "alice-the-admin" },
        "container": { "type": "message", "channel_id": "C0123ABCD", "message_ts": "1700000000.000100" },
        "actions": [{ "action_id": action_id, "value": value, "type": "button" }],
    })
}

fn form(payload: &serde_json::Value) -> Vec<u8> {
    serde_urlencoded::to_string([("payload", payload.to_string())])
        .unwrap()
        .into_bytes()
}

fn sign(secret: &str, timestamp: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("v0:{timestamp}:{}", String::from_utf8_lossy(body)).as_bytes());
    format!("v0={}", hex::encode(mac.finalize().into_bytes()))
}

async fn receive_signed(
    cards: &ApprovalCards,
    secret: &str,
    timestamp: &str,
    body: &[u8],
) -> Result<Received, Refused> {
    cards
        .receive(&Links, timestamp, &sign(secret, timestamp, body), body)
        .await
}

fn now() -> String {
    Utc::now().timestamp().to_string()
}

#[tokio::test]
async fn a_signed_click_by_a_linked_user_is_read_as_that_user() {
    let stub = stub().await;
    let cards = cards(&stub);
    let body = form(&click_payload("U_ALICE", "T_ACME", APPROVE));

    let Received::Click(click) = receive_signed(&cards, SECRET, &now(), &body).await.unwrap()
    else {
        panic!("expected a click");
    };
    assert_eq!(click.user.login, "alice");
    assert!(click.approve);
    assert_eq!(click.task_id, "req-1");
    assert_eq!(click.request_id.to_string(), REQUEST);
    assert_eq!(click.shown_hash, "sha256:abc");
    assert_eq!(
        click.posted,
        PostedNotice {
            connection: "slack-main".to_string(),
            channel: "C0123ABCD".to_string(),
            ts: "1700000000.000100".to_string(),
        }
    );
    assert!(
        stub.paths().is_empty(),
        "a click is read without calling Slack"
    );
}

#[tokio::test]
async fn decline_is_read_as_a_decline() {
    let stub = stub().await;
    let body = form(&click_payload("U_ALICE", "T_ACME", DECLINE));
    let Received::Click(click) = receive_signed(&cards(&stub), SECRET, &now(), &body)
        .await
        .unwrap()
    else {
        panic!("expected a click");
    };
    assert!(!click.approve);
}

#[tokio::test]
async fn a_bad_stale_or_foreign_signature_is_refused_before_the_body_is_read() {
    let stub = stub().await;
    let cards = cards(&stub);
    let body = form(&click_payload("U_ALICE", "T_ACME", APPROVE));
    let stale = (Utc::now().timestamp() - 600).to_string();

    for refused in [
        receive_signed(&cards, "another-apps-secret", &now(), &body).await,
        receive_signed(&cards, SECRET, &stale, &body).await,
        receive_signed(&cards, SECRET, "", &body).await,
        cards.receive(&Links, &now(), "v0=00", &body).await,
        cards.receive(&Links, &now(), "", &body).await,
    ] {
        assert!(matches!(refused, Err(Refused::Unsigned)), "{refused:?}");
    }
    // Junk that is not signed is refused as unsigned, not as malformed: the
    // signature is checked first.
    let junk = cards.receive(&Links, &now(), "v0=00", b"not a form").await;
    assert!(matches!(junk, Err(Refused::Unsigned)));
}

#[tokio::test]
async fn a_click_from_another_workspace_is_refused() {
    let stub = stub().await;
    let body = form(&click_payload("U_ALICE", "T_OTHER", APPROVE));
    let refused = receive_signed(&cards(&stub), SECRET, &now(), &body).await;
    assert!(matches!(refused, Err(Refused::OtherWorkspace)));
}

#[tokio::test]
async fn an_org_wide_install_matches_on_the_enterprise_id() {
    let stub = stub().await;
    let mut cards = cards(&stub);
    if let Some(connection) = cards.connections.get_mut("slack-main") {
        connection.workspace = "E_GRID".to_string();
    }
    let mut payload = click_payload("U_ALICE", "T_ACME", APPROVE);
    payload["enterprise"] = json!({ "id": "E_GRID" });
    let received = receive_signed(&cards, SECRET, &now(), &form(&payload)).await;
    assert!(matches!(received, Ok(Received::Click(_))));
}

#[tokio::test]
async fn an_unlinked_clicker_is_told_so_in_the_thread_and_nothing_else_happens() {
    let stub = stub().await;
    let mut payload = click_payload("U_MALLORY", "T_ACME", APPROVE);
    payload["container"]["thread_ts"] = json!("1699999999.000001");
    let received = receive_signed(&cards(&stub), SECRET, &now(), &form(&payload)).await;
    assert!(matches!(received, Ok(Received::Unlinked)));
    assert_eq!(stub.paths(), ["/chat.postEphemeral"]);
    let told: serde_json::Value = serde_json::from_str(&stub.requests()[0].body).unwrap();
    assert_eq!(told["user"], json!("U_MALLORY"));
    assert_eq!(told["thread_ts"], json!("1699999999.000001"));
}

#[tokio::test]
async fn another_interaction_or_another_button_is_ignored() {
    let stub = stub().await;
    let cards = cards(&stub);
    let shortcut =
        json!({ "type": "shortcut", "team": { "id": "T_ACME" }, "user": { "id": "U_ALICE" } });
    let other_button = click_payload("U_ALICE", "T_ACME", "someone_elses_button");
    for payload in [shortcut, other_button] {
        let received = receive_signed(&cards, SECRET, &now(), &form(&payload)).await;
        assert!(matches!(received, Ok(Received::Ignored)));
    }
}

#[tokio::test]
async fn a_card_is_posted_as_a_reply_in_the_tasks_thread_and_updated_in_place() {
    let stub = stub().await;
    let cards = cards(&stub);
    let mut notice = super::approval_card::tests::notice();
    let to = SlackConversation {
        connection: "slack-main".to_string(),
        channel: "C0123ABCD".to_string(),
        thread_ts: Some("1699999999.000001".to_string()),
    };
    let posted = cards.post(&to, &notice).await.unwrap();
    assert_eq!(posted.ts, "1700000000.000100");
    assert_eq!(posted.channel, "C0123ABCD");
    let post: serde_json::Value = serde_json::from_str(&stub.requests()[0].body).unwrap();
    assert_eq!(post["thread_ts"], json!("1699999999.000001"));

    notice.state = NoticeState::Expired;
    cards.update(&posted, &notice).await.unwrap();
    assert_eq!(stub.paths(), ["/chat.postMessage", "/chat.update"]);
    let update: serde_json::Value = serde_json::from_str(&stub.requests()[1].body).unwrap();
    assert_eq!(update["ts"], json!("1700000000.000100"));
    assert!(!update.to_string().contains(APPROVE));
}

#[test]
fn a_connection_that_is_not_a_declared_slack_entry_fails() {
    let refused = ApprovalCards::from_declared(
        &DeclaredConnections::default(),
        ["slack-main"],
        moatless_core::config::HttpConfig::default().slack,
        "",
    );
    assert!(refused.is_err());
}
