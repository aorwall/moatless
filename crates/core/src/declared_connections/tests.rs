use super::*;

fn users() -> Vec<DeclaredUser> {
    serde_json::from_str(r#"[{"identity":"google|1"},{"bot":{"appKey":"forgejo-bot"}}]"#).unwrap()
}

fn env(name: &str) -> Option<String> {
    name.starts_with("S_").then(|| format!("value-of-{name}"))
}

fn parse_str(raw: &str) -> Result<DeclaredConnections, ConfigError> {
    parse(Some(raw), &users(), env)
}

const FULL: &str = r#"[
  {"provider":"github","key":"github","previousIds":["pc_gh"],"organizations":["soaplabs"],
   "webhookEnv":"S_GH","runAs":{"identity":"google|1"},
   "apps":[{"key":"default","appId":1,"privateKeyEnv":"S_KEY"}]},
  {"provider":"forgejo","key":"forgejo","host":"Git.Example.com","webhookEnv":"S_FJ",
   "oauth":{"clientId":"cid","clientSecretEnv":"S_FJC"},
   "bot":{"user":{"bot":{"appKey":"forgejo-bot"}},"tokenEnv":"S_FJT"},"organizations":["a","b"],
   "webhookBaseUrl":"http://moatless.internal:8080/"},
  {"provider":"slack","key":"slack","workspace":"T1","botTokenEnv":"S_SB","signingSecretEnv":"S_SS"},
  {"provider":"linear","key":"linear","organization":"org-1","webhookEnv":"S_LW",
   "oauth":{"callbackUrl":"https://x/cb","clientIdEnv":"S_LI","clientSecretEnv":"S_LS"}}
]"#;

#[test]
fn parses_every_provider_and_reads_its_secrets() {
    let parsed = parse_str(FULL).expect("valid");
    assert_eq!(parsed.entries.len(), 4);
    let (entry, github) = parsed.github().next().unwrap();
    assert_eq!(entry.previous_ids, vec!["pc_gh"]);
    assert_eq!(github.host, "github.com");
    assert_eq!(github.webhook_secret.as_deref(), Some("value-of-S_GH"));
    let (_, forgejo) = parsed.forgejo().next().unwrap();
    assert_eq!(forgejo.host, "git.example.com");
    assert_eq!(forgejo.bot.as_ref().unwrap().token, "value-of-S_FJT");
    assert_eq!(forgejo.oauth.as_ref().unwrap().client_id, "cid");
    assert_eq!(
        forgejo.webhook_base_url.as_deref(),
        Some("http://moatless.internal:8080")
    );
    let (_, slack) = parsed.slack().next().unwrap();
    assert_eq!(slack.signing_secret, "value-of-S_SS");
    let (_, linear) = parsed.linear().next().unwrap();
    assert_eq!(linear.oauth.client_secret, "value-of-S_LS");
    assert_eq!(github_apps(Some(FULL)).unwrap().len(), 1);
}

#[test]
fn unset_or_blank_declares_none() {
    assert!(parse(None, &[], env).unwrap().entries.is_empty());
    assert!(parse(Some("  "), &[], env).unwrap().entries.is_empty());
}

#[test]
fn a_flawed_entry_fails_the_load() {
    for raw in [
        // unknown provider
        r#"[{"provider":"gitlab","key":"g","host":"h"}]"#,
        // unknown field
        r#"[{"provider":"slack","key":"s","workspace":"T","botTokenEnv":"S_A","signingSecretEnv":"S_B","x":1}]"#,
        // unset secret
        r#"[{"provider":"slack","key":"s","workspace":"T","botTokenEnv":"UNSET","signingSecretEnv":"S_B"}]"#,
        // duplicate key, and a previous id reusing a key
        r#"[{"provider":"slack","key":"s","workspace":"T","botTokenEnv":"S_A","signingSecretEnv":"S_B"},
            {"provider":"slack","key":"s","workspace":"U","botTokenEnv":"S_A","signingSecretEnv":"S_B"}]"#,
        r#"[{"provider":"slack","key":"s","workspace":"T","botTokenEnv":"S_A","signingSecretEnv":"S_B"},
            {"provider":"slack","key":"t","previousIds":["s"],"workspace":"U","botTokenEnv":"S_A","signingSecretEnv":"S_B"}]"#,
        // one account in two entries
        r#"[{"provider":"github","key":"a","organizations":["Org"]},
            {"provider":"github","key":"b","organizations":["org"]}]"#,
        // a user ref auth.users does not declare
        r#"[{"provider":"slack","key":"s","workspace":"T","botTokenEnv":"S_A","signingSecretEnv":"S_B",
             "runAs":{"identity":"google|2"}}]"#,
    ] {
        assert!(parse_str(raw).is_err(), "accepted {raw}");
    }
}
