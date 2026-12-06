//! The hub poller and the snapshot it publishes.

use super::reset_credits;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, TimeZone, Utc};
use moatless_types::agent::Harness;
use moatless_types::http::HttpTimeouts;
use moatless_types::ui_rpc::T3UiRpcConfig;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock, broadcast};
use tracing::{debug, warn};

/// Read cadence. Matches the client's own provider health-check default, so the
/// hub rows age at the same rate as the local provider rows beside them.
const REFRESH_INTERVAL: Duration = Duration::from_mins(1);
const AUTH_FILES_PATH: &str = "/v0/management/auth-files";

/// The `id` of the one source this backend publishes. A T3 environment keys its
/// rows by source id, and the chart configures exactly one hub.
const SOURCE_ID: &str = "cliproxy";

const SESSION_WINDOW_MINS: u64 = 5 * 60;
const WEEK_WINDOW_MINS: u64 = 7 * 24 * 60;

/// Where the hub is and how to read it. Absent when the deployment configures
/// no hub, which is the condition under which the `usageLimitSources`
/// capability is withheld.
#[derive(Clone, Debug)]
struct HubConfig {
    url: String,
    management_key: String,
    label: String,
}

impl HubConfig {
    fn from_settings(settings: &T3UiRpcConfig) -> Option<Self> {
        let url = non_empty(settings.cliproxy_url.clone())?;
        let Some(management_key) = non_empty(settings.cliproxy_management_key.clone()) else {
            // Without a key every management route answers 404, so a URL on its
            // own would publish a source that can only ever report an error.
            warn!(
                "T3_UI_RPC_CLIPROXY_URL is set without T3_UI_RPC_CLIPROXY_MANAGEMENT_KEY; \
                 no usage limit source is published"
            );
            return None;
        };
        let label =
            non_empty(settings.cliproxy_label.clone()).unwrap_or_else(|| "CLIProxyAPI".to_string());
        Some(Self {
            url: url.trim_end_matches('/').to_string(),
            management_key,
            label,
        })
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// A configured hub and the client every read and write to it goes through.
#[derive(Debug)]
pub(super) struct Hub {
    config: HubConfig,
    client: reqwest::Client,
}

impl Hub {
    #[expect(
        clippy::disallowed_methods,
        clippy::expect_used,
        reason = "sets the timeouts `Config::http` holds, and fails as `Client::new` would"
    )]
    fn new(config: HubConfig, timeouts: HttpTimeouts) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(timeouts.connect)
            .timeout(timeouts.total)
            .build()
            .expect("the TLS backend initialises");
        Self { config, client }
    }

    /// `Err` is a credential-free detail the client may render.
    pub(super) async fn management_post(&self, path: &str, body: &Value) -> Result<Value, String> {
        let response = self
            .client
            .post(format!("{}{path}", self.config.url))
            .bearer_auth(&self.config.management_key)
            .json(body)
            .send()
            .await
            .map_err(|error| unreachable_detail(&error))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("The hub refused the request (HTTP {status})."));
        }
        response
            .json()
            .await
            .map_err(|_| "The hub answered with an unexpected shape.".to_string())
    }
}

fn unreachable_detail(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "The hub did not answer in time.".to_string()
    } else {
        "The hub could not be reached.".to_string()
    }
}

/// The published snapshot and the fan-out that tells every open config stream
/// when it changes.
#[derive(Clone, Debug)]
pub struct UsageLimitSources {
    hub: Option<Arc<Hub>>,
    current: Arc<RwLock<Value>>,
    changes: broadcast::Sender<Value>,
    /// Held from a read to its publish, so a poll that read before a
    /// redemption cannot publish over the reading taken after it.
    refresh: Arc<Mutex<()>>,
}

impl UsageLimitSources {
    /// Starts the poller for the configured hub. A deployment with no hub
    /// configured gets an inert value: no task, no capability, and no event.
    pub(crate) fn start(settings: &T3UiRpcConfig, timeouts: HttpTimeouts) -> Self {
        let hub =
            HubConfig::from_settings(settings).map(|config| Arc::new(Hub::new(config, timeouts)));
        let sources = Self::with_hub(hub);
        if sources.hub.is_some() {
            let poller = sources.clone();
            tokio::spawn(async move { poller.poll_forever().await });
        }
        sources
    }

    fn with_hub(hub: Option<Arc<Hub>>) -> Self {
        let (changes, _) = broadcast::channel(8);
        Self {
            hub,
            current: Arc::new(RwLock::new(json!([]))),
            changes,
            refresh: Arc::new(Mutex::new(())),
        }
    }

    /// A value with no hub, for a caller that builds the state without reading
    /// the environment.
    pub fn disabled() -> Self {
        Self::with_hub(None)
    }

    /// A value that publishes `sources` and never changes.
    #[cfg(test)]
    pub(crate) fn fixed(sources: Value) -> Self {
        Self {
            current: Arc::new(RwLock::new(sources)),
            ..Self::with_hub(None)
        }
    }

    /// Whether a hub is configured, and therefore whether this deployment
    /// reports `capabilities.usageLimitSources`. The client drops the event
    /// unless the snapshot declared the capability.
    pub fn configured(&self) -> bool {
        self.hub.is_some()
    }

    /// The current set, as the `usageLimitSourcesUpdated` payload's `sources`.
    pub async fn snapshot(&self) -> Value {
        self.current.read().await.clone()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.changes.subscribe()
    }

    async fn poll_forever(self) {
        let mut ticker = tokio::time::interval(REFRESH_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let _refreshing = self.refresh.lock().await;
            self.read_and_publish().await;
        }
    }

    /// Callers hold [`Self::refresh`].
    async fn read_and_publish(&self) {
        let Some(hub) = &self.hub else { return };
        let next = read_hub(hub).await;
        let mut current = self.current.write().await;
        if *current == next {
            return;
        }
        *current = next.clone();
        drop(current);
        // No subscriber is the steady state — nobody has the Limits view
        // open — so a closed channel is not worth a log line.
        let _ = self.changes.send(next);
    }

    /// Redeem a hub account's reset credit for `provider.consumeResetCredit`,
    /// then publish the reading that follows it.
    ///
    /// `Ok` is a `ProviderConsumeResetCreditResult`; `Err` the detail of a
    /// `UsageLimitSourceError`.
    pub(crate) async fn consume_reset_credit(
        &self,
        source_id: &str,
        account_id: &str,
        credit_id: &str,
    ) -> Result<Value, String> {
        let Some(hub) = self.hub.as_ref().filter(|_| source_id == SOURCE_ID) else {
            return Err("The usage limit source is missing or disabled.".to_string());
        };
        let _refreshing = self.refresh.lock().await;
        let files = fetch_auth_files(hub).await?.files;
        let account = files
            .iter()
            .find(|file| file.name.as_deref().map(str::trim) == Some(account_id))
            .and_then(AuthFile::codex_account)
            .ok_or_else(|| "The Codex hub account is missing or disabled.".to_string())?;
        let result = reset_credits::redeem(hub, &account, credit_id).await?;
        self.read_and_publish().await;
        Ok(result)
    }
}

/// One entry of the hub's `GET /v0/management/auth-files` answer. Only the
/// fields a usage row needs; the hub sends around twenty more.
#[derive(Debug, Deserialize)]
struct AuthFile {
    /// The hub's own id; [`Self::name`] is the id this source reports.
    id: Option<String>,
    name: Option<String>,
    auth_index: Option<String>,
    provider: Option<String>,
    email: Option<String>,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    quota: QuotaObservation,
    /// Codex's decoded ID-token claims. Read loosely: a hub that sent another
    /// shape here would otherwise fail the whole account list.
    #[serde(default)]
    id_token: Value,
}

impl AuthFile {
    fn quota_provider(&self) -> Option<QuotaProvider> {
        QuotaProvider::parse(&self.provider.as_deref().unwrap_or_default().to_lowercase())
    }

    /// `None` unless this is an enabled Codex account the hub can call as.
    fn codex_account(&self) -> Option<reset_credits::CodexAccount> {
        if self.disabled || !matches!(self.quota_provider(), Some(QuotaProvider::Codex)) {
            return None;
        }
        let auth_index = non_empty(self.auth_index.clone())?;
        let hub_id = non_empty(self.id.clone()).or_else(|| non_empty(self.name.clone()))?;
        let chatgpt_account_id = non_empty(
            self.id_token["chatgpt_account_id"]
                .as_str()
                .map(str::to_string),
        );
        Some(reset_credits::CodexAccount {
            auth_index,
            hub_id,
            chatgpt_account_id,
        })
    }
}

/// The hub's passive quota snapshot: the upstream rate-limit headers it last
/// saw for this account, keyed by canonical header name.
#[derive(Debug, Default, Deserialize)]
struct QuotaObservation {
    observed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    signals: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct AuthFilesBody {
    #[serde(default)]
    files: Vec<AuthFile>,
}

async fn read_hub(hub: &Hub) -> Value {
    let checked_at = Utc::now();
    match fetch_auth_files(hub).await {
        Ok(body) => {
            let credits = read_reset_credits(hub, &body.files).await;
            json!([source_row(
                &hub.config,
                checked_at,
                accounts(&body.files, &credits, checked_at),
                None
            )])
        }
        Err(message) => {
            // The row stays with `error` set rather than vanishing, so the user
            // sees a hub that is configured and failing.
            debug!(hub = %hub.config.url, %message, "T3 usage limit source read failed");
            json!([source_row(
                &hub.config,
                checked_at,
                Vec::new(),
                Some(message)
            )])
        }
    }
}

/// Each Codex account's `resetCredits`, keyed by the account id this source
/// reports.
async fn read_reset_credits(hub: &Hub, files: &[AuthFile]) -> BTreeMap<String, Value> {
    let reads = files.iter().filter_map(|file| {
        let id = file.name.as_deref().map(str::trim)?.to_string();
        let account = file.codex_account()?;
        Some(async move { (id, reset_credits::read(hub, &account).await) })
    });
    futures::future::join_all(reads)
        .await
        .into_iter()
        .filter_map(|(id, credits)| Some((id, credits?)))
        .collect()
}

fn source_row(
    hub: &HubConfig,
    checked_at: DateTime<Utc>,
    accounts: Vec<Value>,
    error: Option<String>,
) -> Value {
    let mut row = json!({
        "id": SOURCE_ID,
        "kind": "cliproxy",
        "label": hub.label,
        "checkedAt": iso(checked_at),
        "accounts": accounts,
    });
    if let Some(error) = error {
        row["error"] = json!(error);
    }
    row
}

async fn fetch_auth_files(hub: &Hub) -> Result<AuthFilesBody, String> {
    let response = hub
        .client
        .get(format!("{}{AUTH_FILES_PATH}", hub.config.url))
        .bearer_auth(&hub.config.management_key)
        .send()
        .await
        .map_err(|error| unreachable_detail(&error))?;
    let status = response.status();
    if !status.is_success() {
        // A management key that does not match answers 401, and a hub started
        // without one answers 404 on every management route.
        return Err(format!("The hub refused the request (HTTP {status})."));
    }
    let body = response
        .bytes()
        .await
        .map_err(|_| "The hub's answer could not be read.".to_string())?;
    serde_json::from_slice(&body)
        .map_err(|_| "The hub answered with an unexpected shape.".to_string())
}

fn accounts(
    files: &[AuthFile],
    reset_credits: &BTreeMap<String, Value>,
    checked_at: DateTime<Utc>,
) -> Vec<Value> {
    let mut accounts: Vec<Value> = files
        .iter()
        .filter(|file| !file.disabled)
        .filter_map(|file| {
            let mut account = account(file, checked_at)?;
            if let Some(credits) = account["id"].as_str().and_then(|id| reset_credits.get(id)) {
                account["usageLimits"]["resetCredits"] = credits.clone();
            }
            Some(account)
        })
        .collect();
    accounts.sort_by(|left, right| {
        let key = |value: &Value| {
            (
                value["driver"].as_str().unwrap_or_default().to_string(),
                value["id"].as_str().unwrap_or_default().to_string(),
            )
        };
        key(left).cmp(&key(right))
    });
    accounts
}

/// A hub auth file's provider that reports quota headers.
#[derive(Clone, Copy)]
enum QuotaProvider {
    Claude,
    Codex,
}

impl QuotaProvider {
    /// `None` for every other pooled provider: it reports no quota headers at
    /// all, so a row for one would be a heading with nothing under it.
    ///
    /// arch-allow(agent-id-literal): `codex` names the hub's quota file.
    fn parse(provider: &str) -> Option<Self> {
        match provider {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    fn harness(self) -> Harness {
        match self {
            Self::Claude => Harness::ClaudeCode,
            Self::Codex => Harness::Codex,
        }
    }
}

fn account(file: &AuthFile, checked_at: DateTime<Utc>) -> Option<Value> {
    let id = file
        .name
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    let provider = file.quota_provider()?;
    let windows = match provider {
        QuotaProvider::Claude => claude_windows(&file.quota.signals),
        QuotaProvider::Codex => codex_windows(&file.quota.signals),
    };
    let driver = crate::providers::instance_for(provider.harness());
    let mut account = json!({
        "id": id,
        "driver": driver,
        "usageLimits": {
            "checkedAt": iso(file.quota.observed_at.unwrap_or(checked_at)),
            "windows": windows,
        },
    });
    if let Some(email) = non_empty(file.email.clone()) {
        account["email"] = json!(email);
    }
    if let Some(plan) = plan_label(provider, &file.quota.signals) {
        account["plan"] = json!(plan);
    }
    Some(account)
}

/// Codex names its plan on every response; Claude reports no tier at all, so
/// the row says what it is rather than guessing a plan.
fn plan_label(provider: QuotaProvider, signals: &BTreeMap<String, String>) -> Option<String> {
    match provider {
        QuotaProvider::Claude => Some("Claude Subscription".to_string()),
        QuotaProvider::Codex => {
            signal(signals, "X-Codex-Plan-Type").map(|plan| match plan.to_lowercase().as_str() {
                "plus" => "ChatGPT Plus Subscription".to_string(),
                "pro" => "ChatGPT Pro 20x Subscription".to_string(),
                "team" => "ChatGPT Team Subscription".to_string(),
                "enterprise" => "ChatGPT Enterprise Subscription".to_string(),
                _ => format!("ChatGPT {plan} Subscription"),
            })
        }
    }
}

/// Header lookup is case-insensitive: the hub stores the canonical form Go
/// produced, and a proxy in front of it may have sent another casing.
fn signal<'a>(signals: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    signals
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
        .filter(|value| !value.is_empty())
}

/// Codex sends a used percent per window, so both windows map directly.
/// `primary` is the rolling session and `secondary` the weekly allowance.
fn codex_windows(signals: &BTreeMap<String, String>) -> Vec<Value> {
    let limit_reached = signal(signals, "X-Codex-Limit-Reached")
        .is_some_and(|value| value.eq_ignore_ascii_case("true"));
    [
        ("primary", "Session", "session", SESSION_WINDOW_MINS),
        ("secondary", "Weekly", "weekly", WEEK_WINDOW_MINS),
    ]
    .into_iter()
    .filter_map(|(name, label, kind, default_mins)| {
        let used = signal(
            signals,
            &format!("X-Codex-{}-Used-Percent", capitalize(name)),
        )?
        .parse::<f64>()
        .ok()?;
        let mins = signal(
            signals,
            &format!("X-Codex-{}-Window-Minutes", capitalize(name)),
        )
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(default_mins);
        let resets_at = codex_reset(signals, name);
        Some(window(
            name,
            kind,
            label,
            if limit_reached { 100.0 } else { used },
            mins,
            resets_at,
        ))
    })
    .collect()
}

fn codex_reset(signals: &BTreeMap<String, String>, name: &str) -> Option<DateTime<Utc>> {
    let prefix = format!("X-Codex-{}", capitalize(name));
    if let Some(at) = signal(signals, &format!("{prefix}-Reset-At"))
        .and_then(|value| value.parse::<i64>().ok())
        .and_then(|seconds| Utc.timestamp_opt(seconds, 0).single())
    {
        return Some(at);
    }
    signal(signals, &format!("{prefix}-Reset-After-Seconds"))
        .and_then(|value| value.parse::<i64>().ok())
        .map(|seconds| Utc::now() + chrono::Duration::seconds(seconds))
}

/// Anthropic reports a used fraction per window as `-Utilization`, in 0..1, and
/// a status word beside it. `rejected` pins the window to 100 rather than
/// trusting a fraction the upstream has already stopped honouring.
fn claude_windows(signals: &BTreeMap<String, String>) -> Vec<Value> {
    [
        ("five_hour", "5h", "Session", "session", SESSION_WINDOW_MINS),
        ("seven_day", "7d", "Weekly", "weekly", WEEK_WINDOW_MINS),
        (
            "seven_day_fable",
            "7d_oi",
            "Weekly · Fable",
            "weekly",
            WEEK_WINDOW_MINS,
        ),
    ]
    .into_iter()
    .filter_map(|(id, header, label, kind, mins)| {
        let rejected = signal(
            signals,
            &format!("Anthropic-Ratelimit-Unified-{header}-Status"),
        )
        .is_some_and(|status| status.eq_ignore_ascii_case("rejected"));
        let used = if rejected {
            100.0
        } else {
            signal(
                signals,
                &format!("Anthropic-Ratelimit-Unified-{header}-Utilization"),
            )?
            .parse::<f64>()
            .ok()
            // Rounded to two decimals: `0.0184 * 100.0` is 1.8399999999999999
            // in binary floating point, and that reaches the client verbatim.
            .map(|fraction| ((fraction * 10_000.0).round() / 100.0).clamp(0.0, 100.0))?
        };
        let resets_at = signal(
            signals,
            &format!("Anthropic-Ratelimit-Unified-{header}-Reset"),
        )
        .and_then(|value| value.parse::<i64>().ok())
        .and_then(|seconds| Utc.timestamp_opt(seconds, 0).single());
        Some(window(id, kind, label, used, mins, resets_at))
    })
    .collect()
}

fn window(
    id: &str,
    kind: &str,
    label: &str,
    used_percent: f64,
    window_duration_mins: u64,
    resets_at: Option<DateTime<Utc>>,
) -> Value {
    let mut window = json!({
        "id": id,
        "kind": kind,
        "label": label,
        "usedPercent": used_percent.clamp(0.0, 100.0),
        "windowDurationMins": window_duration_mins,
    });
    if let Some(resets_at) = resets_at {
        window["resetsAt"] = json!(iso(resets_at));
    }
    window
}

fn capitalize(name: &str) -> String {
    let mut chars = name.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().collect::<String>() + chars.as_str()
    })
}

pub(super) fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signals(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    fn file(provider: &str, name: &str, signals: BTreeMap<String, String>) -> AuthFile {
        AuthFile {
            id: Some(name.to_string()),
            name: Some(name.to_string()),
            auth_index: Some(format!("idx-{name}")),
            provider: Some(provider.to_string()),
            email: Some("julius@ping.gg".to_string()),
            disabled: false,
            quota: QuotaObservation {
                observed_at: Utc.timestamp_opt(1_764_000_000, 0).single(),
                signals,
            },
            id_token: Value::Null,
        }
    }

    fn checked_at() -> DateTime<Utc> {
        Utc.timestamp_opt(1_764_003_600, 0)
            .single()
            .expect("a fixed timestamp is valid")
    }

    #[test]
    fn codex_windows_carry_the_percent_the_hub_observed() {
        let account = account(
            &file(
                "codex",
                "codex-7f42123a-julius@ping.gg-pro.json",
                signals(&[
                    ("X-Codex-Plan-Type", "pro"),
                    ("X-Codex-Primary-Used-Percent", "42.5"),
                    ("X-Codex-Primary-Window-Minutes", "300"),
                    ("X-Codex-Primary-Reset-At", "1764010800"),
                    ("X-Codex-Secondary-Used-Percent", "12"),
                    ("X-Codex-Secondary-Window-Minutes", "10080"),
                ]),
            ),
            checked_at(),
        )
        .expect("a codex account maps to a row");

        assert_eq!(account["driver"], "codex");
        assert_eq!(account["email"], "julius@ping.gg");
        assert_eq!(account["plan"], "ChatGPT Pro 20x Subscription");
        assert_eq!(
            account["usageLimits"]["windows"],
            json!([
                {
                    "id": "primary",
                    "kind": "session",
                    "label": "Session",
                    "usedPercent": 42.5,
                    "windowDurationMins": 300,
                    "resetsAt": "2025-11-24T19:00:00.000Z",
                },
                {
                    "id": "secondary",
                    "kind": "weekly",
                    "label": "Weekly",
                    "usedPercent": 12.0,
                    "windowDurationMins": 10080,
                },
            ])
        );
    }

    #[test]
    fn a_codex_limit_reached_header_pins_every_window_full() {
        let windows = codex_windows(&signals(&[
            ("X-Codex-Limit-Reached", "true"),
            ("X-Codex-Primary-Used-Percent", "88"),
        ]));

        assert_eq!(windows[0]["usedPercent"], 100.0);
    }

    #[test]
    fn a_claude_window_reports_the_utilization_fraction_as_a_percent() {
        let windows = claude_windows(&signals(&[
            ("Anthropic-Ratelimit-Unified-5h-Status", "allowed"),
            ("Anthropic-Ratelimit-Unified-5h-Utilization", "0.0184"),
            ("Anthropic-Ratelimit-Unified-7d-Status", "allowed_warning"),
            ("Anthropic-Ratelimit-Unified-7d-Utilization", "0.82"),
            ("Anthropic-Ratelimit-Unified-7d-Reset", "1764010800"),
        ]));

        assert_eq!(
            windows,
            vec![
                json!({
                    "id": "five_hour",
                    "kind": "session",
                    "label": "Session",
                    "usedPercent": 1.84,
                    "windowDurationMins": 300,
                }),
                json!({
                    "id": "seven_day",
                    "kind": "weekly",
                    "label": "Weekly",
                    "usedPercent": 82.0,
                    "windowDurationMins": 10080,
                    "resetsAt": "2025-11-24T19:00:00.000Z",
                }),
            ]
        );
    }

    /// A rejected window is exhausted whatever fraction came with it, so the
    /// status wins over `-Utilization` rather than averaging with it.
    #[test]
    fn a_rejected_claude_window_is_full_even_when_its_fraction_is_lower() {
        let windows = claude_windows(&signals(&[
            ("Anthropic-Ratelimit-Unified-5h-Status", "rejected"),
            ("Anthropic-Ratelimit-Unified-5h-Utilization", "0.91"),
        ]));

        assert_eq!(windows[0]["usedPercent"], 100.0);
    }

    #[test]
    fn a_claude_window_with_a_status_but_no_fraction_reports_nothing() {
        assert!(
            claude_windows(&signals(&[(
                "Anthropic-Ratelimit-Unified-5h-Status",
                "allowed"
            )]))
            .is_empty()
        );
    }

    #[test]
    fn an_account_the_hub_has_never_seen_a_response_for_reports_no_windows() {
        let account = account(
            &file("claude", "claude-julius@ping.gg.json", signals(&[])),
            checked_at(),
        )
        .expect("a claude account maps to a row");

        assert_eq!(account["usageLimits"]["windows"], json!([]));
        assert_eq!(account["plan"], "Claude Subscription");
    }

    #[test]
    fn a_provider_that_reports_no_quota_headers_gets_no_row() {
        assert!(
            account(
                &file("gemini", "gemini-julius@ping.gg.json", signals(&[])),
                checked_at()
            )
            .is_none()
        );
        assert!(
            accounts(
                &[AuthFile {
                    disabled: true,
                    ..file("codex", "codex-julius@ping.gg.json", signals(&[]))
                }],
                &BTreeMap::new(),
                checked_at()
            )
            .is_empty()
        );
    }

    #[test]
    fn accounts_sort_by_driver_then_file_name() {
        let rows = accounts(
            &[
                file("codex", "codex-b.json", signals(&[])),
                file("claude", "claude-b.json", signals(&[])),
                file("claude", "claude-a.json", signals(&[])),
            ],
            &BTreeMap::new(),
            checked_at(),
        );

        let ids: Vec<&str> = rows.iter().filter_map(|row| row["id"].as_str()).collect();
        assert_eq!(ids, vec!["claude-a.json", "claude-b.json", "codex-b.json"]);
    }

    #[test]
    fn a_failed_read_keeps_the_row_and_names_the_failure() {
        let hub = HubConfig {
            url: "http://hub:8317".to_string(),
            management_key: "key".to_string(),
            label: "CLIProxyAPI".to_string(),
        };

        let row = source_row(&hub, checked_at(), Vec::new(), Some("nope".to_string()));

        assert_eq!(row["id"], SOURCE_ID);
        assert_eq!(row["label"], "CLIProxyAPI");
        assert_eq!(row["accounts"], json!([]));
        assert_eq!(row["error"], "nope");
    }

    /// A hub with one Codex and one Claude account, whose Codex account holds
    /// two credits until one is redeemed. Records every management call.
    struct FakeHub {
        sources: UsageLimitSources,
        calls: Arc<std::sync::Mutex<Vec<(String, Value)>>>,
    }

    async fn fake_hub() -> FakeHub {
        use axum::routing::{get, post};
        let calls: Arc<std::sync::Mutex<Vec<(String, Value)>>> = Arc::default();
        let redeemed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let credit = |id: &str| {
            json!({"id": id, "status": "available", "reset_type": "codex_rate_limits",
                   "expires_at": "2999-01-01T00:00:00Z"})
        };
        let (live, spent) = (
            json!({"credits": [credit("c-1"), credit("c-2")]}),
            json!({"credits": [credit("c-2")]}),
        );
        let app =
            axum::Router::new()
                .route(
                    "/v0/management/auth-files",
                    get(|| async {
                        axum::Json(json!({"files": [
                            {"id": "codex-a", "name": "codex-a.json", "auth_index": "idx-a",
                             "provider": "codex", "id_token": {"chatgpt_account_id": "ws-1"}},
                            {"id": "claude-b", "name": "claude-b.json", "auth_index": "idx-b",
                             "provider": "claude"},
                        ]}))
                    }),
                )
                .route(
                    "/v0/management/api-call",
                    post({
                        let (calls, redeemed) = (calls.clone(), redeemed.clone());
                        move |axum::Json(body): axum::Json<Value>| {
                            calls
                                .lock()
                                .unwrap()
                                .push(("api-call".into(), body.clone()));
                            let reply = if body["method"] == "POST" {
                                redeemed.store(true, std::sync::atomic::Ordering::SeqCst);
                                json!({"code": "reset"})
                            } else if redeemed.load(std::sync::atomic::Ordering::SeqCst) {
                                spent.clone()
                            } else {
                                live.clone()
                            };
                            async move {
                                axum::Json(json!({"status_code": 200, "body": reply.to_string()}))
                            }
                        }
                    }),
                )
                .route(
                    "/v0/management/reset-quota",
                    post({
                        let calls = calls.clone();
                        move |axum::Json(body): axum::Json<Value>| {
                            calls.lock().unwrap().push(("reset-quota".into(), body));
                            async { axum::Json(json!({"status": "ok"})) }
                        }
                    }),
                );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let hub = Hub::new(
            HubConfig {
                url,
                management_key: "key".to_string(),
                label: "CLIProxyAPI".to_string(),
            },
            HttpTimeouts {
                connect: std::time::Duration::from_secs(1),
                total: std::time::Duration::from_secs(5),
            },
        );
        FakeHub {
            sources: UsageLimitSources::with_hub(Some(Arc::new(hub))),
            calls,
        }
    }

    fn account_row<'a>(snapshot: &'a Value, id: &str) -> &'a Value {
        snapshot[0]["accounts"]
            .as_array()
            .expect("accounts")
            .iter()
            .find(|account| account["id"] == id)
            .expect("the account has a row")
    }

    #[test]
    fn a_codex_file_is_recognised_whatever_the_casing_of_its_provider() {
        let codex = file("Codex", "codex-a.json", signals(&[]));
        assert!(account(&codex, checked_at()).is_some());
        assert!(codex.codex_account().is_some());
    }

    #[tokio::test]
    async fn a_codex_account_reports_its_reset_credits_and_a_claude_account_none() {
        let fake = fake_hub().await;
        fake.sources.read_and_publish().await;
        let snapshot = fake.sources.snapshot().await;

        let codex = &account_row(&snapshot, "codex-a.json")["usageLimits"]["resetCredits"];
        assert_eq!(codex["availableCount"], 2);
        assert_eq!(codex["nextCreditId"], "c-1");
        let claude = &account_row(&snapshot, "claude-b.json")["usageLimits"];
        assert!(claude.get("resetCredits").is_none());

        let calls = fake.calls.lock().unwrap();
        let (_, read) = calls.first().expect("one credit read");
        assert_eq!(read["auth_index"], "idx-a");
        assert_eq!(read["header"]["Chatgpt-Account-Id"], "ws-1");
        assert_eq!(read["header"]["Authorization"], "Bearer $TOKEN$");
    }

    #[tokio::test]
    async fn redeeming_a_credit_clears_the_hub_cooldown_and_publishes_the_new_count() {
        let fake = fake_hub().await;
        let mut changes = fake.sources.subscribe();

        let result = fake
            .sources
            .consume_reset_credit(SOURCE_ID, "codex-a.json", "c-1")
            .await
            .expect("redeemed");

        assert_eq!(result, json!({"outcome": "reset"}));
        let calls = fake.calls.lock().unwrap().clone();
        let (_, consume) = calls
            .iter()
            .find(|(_, body)| body["method"] == "POST")
            .expect("a consume call");
        let data: Value = serde_json::from_str(consume["data"].as_str().unwrap()).unwrap();
        assert_eq!(data["credit_id"], "c-1");
        assert_eq!(
            data["redeem_request_id"],
            "37ef57b6-27fa-5447-a92f-0a8fd200f975"
        );
        assert!(
            calls
                .iter()
                .any(|(path, body)| path == "reset-quota" && body["auth_index"] == "idx-a")
        );
        let published = changes
            .try_recv()
            .expect("the reading after it was published");
        let codex = &account_row(&published, "codex-a.json")["usageLimits"]["resetCredits"];
        assert_eq!(codex["availableCount"], 1);
    }

    #[tokio::test]
    async fn a_credit_on_an_unknown_source_or_a_non_codex_account_is_refused() {
        let fake = fake_hub().await;
        let other_source = fake
            .sources
            .consume_reset_credit("elsewhere", "codex-a.json", "c-1")
            .await;
        assert_eq!(
            other_source.unwrap_err(),
            "The usage limit source is missing or disabled."
        );
        let claude = fake
            .sources
            .consume_reset_credit(SOURCE_ID, "claude-b.json", "c-1")
            .await;
        assert_eq!(
            claude.unwrap_err(),
            "The Codex hub account is missing or disabled."
        );
        assert!(fake.calls.lock().unwrap().is_empty());
    }
}
