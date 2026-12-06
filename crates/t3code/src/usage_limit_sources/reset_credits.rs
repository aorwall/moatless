//! Codex usage-reset credits on hub accounts, read with each poll and redeemed
//! by `provider.consumeResetCredit`.
//!
//! Ports T3's `apps/server/src/usage/cliproxyApi.ts`. Both go through the hub's
//! `POST /v0/management/api-call`, which sends one request upstream with the
//! account's own token in place of `$TOKEN$`.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::sources::{Hub, iso};

const API_CALL_PATH: &str = "/v0/management/api-call";
const RESET_QUOTA_PATH: &str = "/v0/management/reset-quota";
const CREDIT_URL: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";

/// The credit list is optional on a reading, so a slow one must not hold the
/// whole poll at the hub's own timeout.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// T3's `CREDIT_REDEEM_NAMESPACE`. The same bytes give the same request id a
/// T3 server would send, so a retry from either deduplicates upstream.
const REDEEM_NAMESPACE: Uuid = Uuid::from_bytes([
    0x6f, 0x1c, 0x2a, 0x9e, 0x2d, 0x4b, 0x4c, 0x1e, 0x9a, 0x7f, 0x3b, 0x8d, 0x5e, 0x0c, 0x1a, 0x42,
]);

/// What the hub needs to call upstream as one Codex account.
pub(super) struct CodexAccount {
    pub(super) auth_index: String,
    /// The hub's own id for the account, when the ChatGPT workspace is unknown.
    pub(super) hub_id: String,
    pub(super) chatgpt_account_id: Option<String>,
}

impl CodexAccount {
    fn headers(&self) -> Value {
        let mut headers = json!({
            "Authorization": "Bearer $TOKEN$",
            "Content-Type": "application/json",
            "OpenAI-Beta": "codex-1",
            "Originator": "Codex Desktop",
        });
        if let Some(workspace) = &self.chatgpt_account_id {
            headers["Chatgpt-Account-Id"] = json!(workspace);
        }
        headers
    }

    /// The redemption's idempotency key: `UUIDv5` over the account and credit,
    /// so a retry after a lost answer addresses the same claim.
    fn request_id(&self, credit_id: &str) -> Uuid {
        let account = self.chatgpt_account_id.as_deref().unwrap_or(&self.hub_id);
        Uuid::new_v5(
            &REDEEM_NAMESPACE,
            format!("{account}:{credit_id}").as_bytes(),
        )
    }
}

#[derive(Deserialize)]
struct ApiCallResponse {
    status_code: u16,
    #[serde(default)]
    body: String,
}

/// `Err` is a credential-free detail the client renders: the hub's answer can
/// carry the account's token, so nothing from it is quoted.
async fn api_call(
    hub: &Hub,
    account: &CodexAccount,
    url: &str,
    data: Option<&Value>,
) -> Result<String, String> {
    let mut request = json!({
        "auth_index": account.auth_index,
        "method": if data.is_some() { "POST" } else { "GET" },
        "url": url,
        "header": account.headers(),
    });
    if let Some(data) = data {
        request["data"] = json!(data.to_string());
    }
    let response = hub.management_post(API_CALL_PATH, &request).await?;
    let response: ApiCallResponse = serde_json::from_value(response)
        .map_err(|_| "The hub answered with an unexpected shape.".to_string())?;
    if !(200..300).contains(&response.status_code) {
        return Err(format!(
            "The provider refused the hub request (HTTP {}).",
            response.status_code
        ));
    }
    Ok(response.body)
}

/// The account's `resetCredits`, or `None` when the list could not be read in
/// time: an unread list is absent, not zero.
pub(super) async fn read(hub: &Hub, account: &CodexAccount) -> Option<Value> {
    let body = tokio::time::timeout(READ_TIMEOUT, api_call(hub, account, CREDIT_URL, None))
        .await
        .ok()?
        .ok()?;
    credits_from(&body, Utc::now())
}

#[derive(Deserialize)]
struct CreditList {
    credits: Vec<Credit>,
}

#[derive(Deserialize)]
struct Credit {
    id: String,
    status: String,
    reset_type: String,
    expires_at: DateTime<Utc>,
}

/// Live Codex credits, soonest to expire first, as `ServerProviderResetCredits`.
fn credits_from(body: &str, now: DateTime<Utc>) -> Option<Value> {
    let list: CreditList = serde_json::from_str(body).ok()?;
    let mut live: Vec<Credit> = list
        .credits
        .into_iter()
        .filter(|credit| {
            credit.reset_type == "codex_rate_limits"
                && credit.status == "available"
                && credit.expires_at > now
                && !credit.id.trim().is_empty()
        })
        .collect();
    live.sort_by_key(|credit| credit.expires_at);
    let mut credits = json!({ "availableCount": live.len() });
    if let Some(next) = live.first() {
        credits["nextCreditId"] = json!(next.id);
        credits["nextExpiresAt"] = json!(iso(next.expires_at));
    }
    Some(credits)
}

#[derive(Deserialize)]
struct ConsumeResponse {
    code: String,
}

/// Redeem `credit_id`, then clear the hub's own cooldown for the account so
/// routing to it resumes now rather than when the cooldown would have lapsed.
///
/// `Ok` is a `ProviderConsumeResetCreditResult`; `Err` a
/// `UsageLimitSourceError` detail.
pub(super) async fn redeem(
    hub: &Hub,
    account: &CodexAccount,
    credit_id: &str,
) -> Result<Value, String> {
    let data = json!({
        "redeem_request_id": account.request_id(credit_id).to_string(),
        "credit_id": credit_id,
    });
    let body = api_call(hub, account, &format!("{CREDIT_URL}/consume"), Some(&data)).await?;
    let outcome = serde_json::from_str::<ConsumeResponse>(&body)
        .ok()
        .and_then(|response| outcome(&response.code))
        .ok_or_else(|| "The hub returned an unexpected reset-credit response.".to_string())?;
    let mut result = json!({ "outcome": outcome });
    if matches!(outcome, "reset" | "alreadyRedeemed") {
        let cleared = hub
            .management_post(
                RESET_QUOTA_PATH,
                &json!({ "auth_index": account.auth_index }),
            )
            .await;
        if cleared.is_err() {
            result["warning"] = json!(
                "Credit redeemed, but the hub cooldown could not be cleared. \
                 Routing may resume after its cooldown expires."
            );
        }
    }
    Ok(result)
}

fn outcome(code: &str) -> Option<&'static str> {
    Some(match code {
        "reset" => "reset",
        "nothing_to_reset" => "nothingToReset",
        "no_credit" => "noCredit",
        "already_redeemed" => "alreadyRedeemed",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.timestamp_opt(1_764_003_600, 0).single().expect("valid")
    }

    fn account(workspace: Option<&str>) -> CodexAccount {
        CodexAccount {
            auth_index: "idx-1".to_string(),
            hub_id: "codex-a.json".to_string(),
            chatgpt_account_id: workspace.map(str::to_string),
        }
    }

    #[test]
    fn only_live_codex_credits_count_and_the_soonest_is_next() {
        let body = json!({"credits": [
            {"id": "later", "status": "available", "reset_type": "codex_rate_limits",
             "expires_at": "2025-12-01T00:00:00Z"},
            {"id": "sooner", "status": "available", "reset_type": "codex_rate_limits",
             "expires_at": "2025-11-30T00:00:00Z"},
            {"id": "used", "status": "redeemed", "reset_type": "codex_rate_limits",
             "expires_at": "2025-12-01T00:00:00Z"},
            {"id": "expired", "status": "available", "reset_type": "codex_rate_limits",
             "expires_at": "2025-11-01T00:00:00Z"},
            {"id": "other", "status": "available", "reset_type": "something_else",
             "expires_at": "2025-12-01T00:00:00Z"},
        ]});
        let credits = credits_from(&body.to_string(), now()).expect("credits");
        assert_eq!(
            credits,
            json!({
                "availableCount": 2,
                "nextCreditId": "sooner",
                "nextExpiresAt": "2025-11-30T00:00:00.000Z",
            })
        );
    }

    #[test]
    fn no_live_credit_reports_zero_and_no_next() {
        let credits = credits_from(r#"{"credits": []}"#, now()).expect("credits");
        assert_eq!(credits, json!({ "availableCount": 0 }));
    }

    #[test]
    fn an_unreadable_list_reports_nothing_rather_than_zero() {
        assert!(credits_from("<html>", now()).is_none());
    }

    /// The ids T3's own `creditRedeemRequestId` derives for the same pairs, so
    /// a retry from a T3 server and from here address one claim.
    #[test]
    fn the_request_id_is_the_one_t3_derives() {
        assert_eq!(
            account(Some("ws-1")).request_id("credit-1").to_string(),
            "116cb6db-49e0-57e3-8120-4901ad8270ac"
        );
        assert_eq!(
            account(None).request_id("credit-1").to_string(),
            "4c48b23c-c5e6-5f7e-88b7-742793d6a5e3"
        );
    }

    #[test]
    fn upstream_codes_map_to_the_contract_outcomes() {
        assert_eq!(outcome("nothing_to_reset"), Some("nothingToReset"));
        assert_eq!(outcome("already_redeemed"), Some("alreadyRedeemed"));
        assert_eq!(outcome("cooldown"), None);
    }
}
