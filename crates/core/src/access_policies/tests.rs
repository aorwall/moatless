use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::{Value as Json, json};

use super::*;

/// An example deployment's values as the chart renders them: a trusted and a
/// sealed profile, Workspaces with and without one, people and a bot.
const EXAMPLE_VALUES: &str = include_str!("example-values.json");
/// Example `accessPolicies` for [`EXAMPLE_VALUES`].
const EXAMPLE_POLICIES: &str = include_str!("example-policies.json");
/// `explain` of every policy [`EXAMPLE_VALUES`] loads, one block per policy.
const EXAMPLE_EXPLAIN: &str = include_str!("example-explain.txt");
/// `explain` of the declared policies in [`EXAMPLE_POLICIES`].
const EXAMPLE_POLICIES_EXPLAIN: &str = include_str!("example-policies-explain.txt");

struct Values {
    users: Vec<DeclaredUser>,
    workspaces: DeclaredWorkspaces,
    profiles: SandboxProfiles,
    services: ServiceProxies,
}

fn values(extra_services: &[&str]) -> Values {
    let example: Json = serde_json::from_str(EXAMPLE_VALUES).expect("fixture is JSON");
    let env: BTreeMap<&str, String> = [
        ("SANDBOX_PROFILES", example["SANDBOX_PROFILES"].to_string()),
        (
            "SANDBOX_ROLE_DEFAULTS",
            example["SANDBOX_ROLE_DEFAULTS"].to_string(),
        ),
        ("K8S_BACKEND_SERVICE_IP", "10.0.0.2".to_string()),
        ("EGRESS_AUTHZ_TOKEN", "token".to_string()),
    ]
    .into();
    let profiles =
        SandboxProfiles::from_env(|key| env.get(key).cloned()).expect("fixture profiles load");
    let names = example["services"]
        .as_array()
        .expect("services")
        .iter()
        .filter_map(Json::as_str)
        .chain(extra_services.iter().copied());
    let services: serde_json::Map<String, Json> = names
        .enumerate()
        .map(|(i, name)| {
            let spec = json!({
                "upstream": format!("https://service-{i}.example.com"),
                "credential": {"secret": format!("SERVICE_{i}_TOKEN"), "inject": {"style": "bearer"}},
                "availability": "granted",
                "rules": [{"methods": ["GET"], "path": "/api/health"}],
            });
            (name.to_string(), spec)
        })
        .collect();
    Values {
        users: crate::declared_users::parse(Some(example["DECLARED_USERS_JSON"].to_string()))
            .expect("fixture users load"),
        workspaces: crate::declared_workspaces::parse(
            Some(example["DECLARED_WORKSPACES_JSON"].to_string()),
            None,
        )
        .expect("fixture workspaces load"),
        profiles,
        services: ServiceProxies::parse(Some(&Json::Object(services).to_string()))
            .expect("fixture services load"),
    }
}

fn load_with(values: &Values, access: Option<&str>) -> Result<AccessPolicies, String> {
    AccessPolicies::load(
        access,
        None,
        &values.users,
        &values.workspaces,
        &values.profiles,
        &values.services,
    )
}

/// Compare `actual` with the snapshot `expected` read from `file`, or write
/// it there under `UPDATE_SNAPSHOTS=1`.
fn snapshot(file: &str, expected: &str, actual: &str) {
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        let path = format!("{}/src/access_policies/{file}", env!("CARGO_MANIFEST_DIR"));
        std::fs::write(path, actual).expect("snapshot written");
        return;
    }
    assert_eq!(
        actual, expected,
        "rerun with UPDATE_SNAPSHOTS=1 to accept the new explain output"
    );
}

/// The `explain` of each policy `names` picks, as `moat policy explain`
/// prints it.
fn explain_all(policies: &AccessPolicies, names: impl Fn(&str) -> bool) -> String {
    let mut out = String::new();
    for name in policies.policies().names().filter(|n| names(n)) {
        let _ = writeln!(out, "== {name}");
        for row in policies.explain(name).expect("listed policy explains") {
            let _ = writeln!(out, "{:<28} {:<40} {}", row.lever, row.value, row.source);
        }
    }
    out
}

#[test]
fn values_without_access_policies_load_into_open_compatibility_policies() {
    let policies = load_with(&values(&[]), None).expect("the values load");
    assert!(!policies.declared());
    let actual = explain_all(&policies, |_| true);
    snapshot("example-explain.txt", EXAMPLE_EXPLAIN, &actual);
}

#[test]
fn a_user_without_a_policy_takes_its_roles_compatibility_policy() {
    let values = values(&[]);
    let policies = load_with(&values, None).expect("loads");
    let admin = values
        .users
        .iter()
        .find(|u| u.role == Some(UserRole::Admin))
        .expect("an admin");
    let policy = |user| policies.user_policy(Some(user), false, false, UserRole::User);
    assert_eq!(policy(admin), Ok("compatibility:role:admin".into()));
    let bot = values
        .users
        .iter()
        .find(|u| u.bot.is_some())
        .expect("a bot");
    assert_eq!(policy(bot), Ok("compatibility:role:user".into()));
}

#[test]
fn a_workspace_takes_its_compatibility_policy_which_names_only_its_profile() {
    let values = values(&[]);
    let policies = load_with(&values, None).expect("loads");
    let entry = |key: &str| {
        values
            .workspaces
            .entries
            .iter()
            .find(|w| w.key == key)
            .expect("entry")
    };
    assert_eq!(
        policies.workspace_policy(entry("prod-logs"), false),
        "compatibility:workspace:prod-logs"
    );
    let rows = policies
        .explain("compatibility:workspace:prod-logs")
        .expect("explains");
    let profiles = rows.iter().find(|r| r.lever == "profiles").expect("row");
    assert_eq!(profiles.value, "prod-observability");
    let read = rows
        .iter()
        .find(|r| r.lever == "audience.read")
        .expect("row");
    assert_eq!(read.source, "unset: unrestricted");
}

#[test]
fn declaring_access_policies_requires_every_user_to_name_one() {
    let values = values(&["grafana-prod"]);
    let access = json!({"policies": {"member": {"services": ["grafana"]}}}).to_string();
    let err = load_with(&values, Some(&access)).expect_err("users name no policy");
    assert!(err.contains("names no policy"), "{err}");

    let mut named = values;
    for user in &mut named.users {
        user.policy = Some("member".into());
    }
    let policies = load_with(&named, Some(&access)).expect("every user names one");
    assert!(policies.declared());
    assert_eq!(
        policies.user_policy(Some(&named.users[0]), false, false, UserRole::User),
        Ok("member".into())
    );
}

#[test]
fn a_reference_to_an_unknown_policy_or_lever_fails_the_load() {
    let mut values = values(&[]);
    values.users[0].policy = Some("nobody".into());
    let err = load_with(&values, None).expect_err("unknown user policy");
    assert!(err.contains("`nobody`"), "{err}");
    values.users[0].policy = None;

    values.workspaces.entries[0].policy = Some("missing".into());
    let err = load_with(&values, None).expect_err("unknown workspace policy");
    assert!(err.contains("`missing`"), "{err}");
    values.workspaces.entries[0].policy = None;

    let err = load_with(&values, Some(r#"{"policies": {"a": {"servises": []}}}"#))
        .expect_err("unknown lever");
    assert!(err.contains("`servises` is not a lever"), "{err}");
    let err = load_with(&values, Some(r#"{"default": "open"}"#)).expect_err("no default key");
    assert!(err.contains("default"), "{err}");
}

#[test]
fn a_policy_a_workspace_names_does_not_mix_sealed_and_trusted_profiles() {
    let mut values = values(&["grafana-prod"]);
    for user in &mut values.users {
        user.policy = Some("admin".into());
    }
    load_with(&values, Some(EXAMPLE_POLICIES)).expect("a user policy may mix them");

    let prod_logs = values
        .workspaces
        .entries
        .iter()
        .position(|w| w.key == "prod-logs")
        .expect("prod-logs");
    values.workspaces.entries[prod_logs].policy = Some("observe".into());
    let loaded = load_with(&values, Some(EXAMPLE_POLICIES)).expect("a sealed policy");
    assert_eq!(
        loaded.isolation("observe"),
        Some(moatless_access::Isolation::Sealed)
    );
    assert_eq!(loaded.isolation("admin"), None);

    values.workspaces.entries[prod_logs].policy = Some("admin".into());
    let err = load_with(&values, Some(EXAMPLE_POLICIES)).expect_err("a workspace's mixed policy");
    assert!(
        err.contains("policy `admin`, which workspaces `prod-logs` names, lists Sealed profiles (prod-observability) beside Trusted ones (default-user, nonprod)"),
        "{err}"
    );
    values.workspaces.entries[prod_logs].policy = None;

    values.workspaces.defaults.policy = Some("admin".into());
    let err = load_with(&values, Some(EXAMPLE_POLICIES)).expect_err("the defaults' mixed policy");
    assert!(err.contains("which workspaceDefaults names"), "{err}");
}

#[test]
fn a_workspace_policy_is_a_name_and_never_an_inline_body() {
    let workspaces = json!([{"key": "api", "repositories": [], "policy": {"services": []}}]);
    let err = crate::declared_workspaces::parse(Some(workspaces.to_string()), None)
        .expect_err("an inline body is refused")
        .to_string();
    assert!(err.contains("expected a string"), "{err}");
}

#[test]
fn example_policies_load_flat_each_the_source_of_every_lever_it_sets() {
    let mut values = values(&["grafana-prod"]);
    for user in &mut values.users {
        user.policy = Some("member".into());
    }
    let loaded = load_with(&values, Some(EXAMPLE_POLICIES)).expect("the example policies load");
    let declared = explain_all(&loaded, |n| !n.starts_with(COMPATIBILITY_PREFIX));
    snapshot(
        "example-policies-explain.txt",
        EXAMPLE_POLICIES_EXPLAIN,
        &declared,
    );
    let rows = loaded.explain("admin").expect("explains");
    let profiles = rows.iter().find(|r| r.lever == "profiles").expect("row");
    assert_eq!(profiles.source, "admin");
    assert!(
        profiles.value.contains("prod-observability"),
        "{}",
        profiles.value
    );
    let feedback = rows
        .iter()
        .find(|r| r.lever == "feedback.read")
        .expect("row");
    assert_eq!(feedback.value, "true");
}

#[test]
fn a_service_account_that_creates_pods_needs_restricted_pod_security() {
    let values = values(&[]);
    let pods = json!({"moatless-nonprod": {"namespaceRules": [{
        "namespaces": ["preview-*"],
        "rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["create"]}],
    }]}})
    .to_string();
    let err = AccessPolicies::load(
        None,
        Some(&pods),
        &values.users,
        &values.workspaces,
        &values.profiles,
        &values.services,
    )
    .expect_err("creates pods without restricted");
    assert!(err.contains("podSecurity: restricted"), "{err}");

    let cluster = json!({"moatless-nonprod": {"clusterRules": [
        {"apiGroups": [""], "resources": ["replicationcontrollers"], "verbs": ["create"]},
    ]}})
    .to_string();
    let err = AccessPolicies::load(
        None,
        Some(&cluster),
        &values.users,
        &values.workspaces,
        &values.profiles,
        &values.services,
    )
    .expect_err("a cluster rule creates pods");
    assert!(err.contains("clusterRules[0] creates pods"), "{err}");
}

#[test]
fn once_declared_an_account_takes_only_a_declared_policy_and_without_one_is_refused() {
    let mut values = values(&[]);
    for user in &mut values.users {
        user.policy = Some("member".into());
    }
    let access = |extra: Json| {
        let mut access = json!({"policies": {"member": {"services": ["grafana"]}}});
        if let (Json::Object(a), Json::Object(e)) = (&mut access, extra) {
            a.extend(e);
        }
        access.to_string()
    };
    values.users[0].policy = Some("compatibility:role:admin".into());
    let err = load_with(&values, Some(&access(json!({})))).expect_err("a generated name");
    assert!(err.contains("compatibility:role:admin"), "{err}");
    values.users[0].policy = Some("member".into());

    let policies = load_with(&values, Some(&access(json!({})))).expect("loads");
    assert!(
        policies
            .user_policy(None, false, false, UserRole::Admin)
            .is_err()
    );
    assert!(
        policies
            .user_policy(None, true, false, UserRole::Admin)
            .is_err()
    );
    let mut unnamed = values.users[0].clone();
    unnamed.policy = None;
    assert!(
        policies
            .user_policy(Some(&unnamed), false, false, UserRole::User)
            .is_err()
    );

    let built_in = access(json!({"builtInAdmins": "member"}));
    let policies = load_with(&values, Some(&built_in)).expect("loads");
    assert_eq!(
        policies.user_policy(None, true, false, UserRole::Admin),
        Ok("member".into())
    );
    assert!(
        policies
            .user_policy(None, false, false, UserRole::Admin)
            .is_err()
    );

    let err = load_with(&values, Some(&access(json!({"builtInAdmins": "nobody"}))))
        .expect_err("unknown built-in policy");
    assert!(err.contains("`nobody`"), "{err}");
}

#[test]
fn access_policies_with_no_policy_or_no_account_to_take_one_fail_the_load() {
    let mut values = values(&[]);
    let err = load_with(&values, Some(r#"{"ceiling": {"delegate": {"depth": 1}}}"#))
        .expect_err("no policy");
    assert!(err.contains("declares no policy"), "{err}");
    values.users.clear();
    let err = load_with(&values, Some(r#"{"policies": {"member": {}}}"#)).expect_err("no account");
    assert!(
        err.contains("no\naccount") || err.contains("no account"),
        "{err}"
    );
}

#[test]
fn a_workspace_id_finds_its_entry_and_an_undeclared_one_takes_the_defaults() {
    let values = values(&[]);
    let policies = load_with(&values, None).expect("loads");
    assert_eq!(
        policies.workspace_policy_of(&values.workspaces, "ws_prod-logs"),
        "compatibility:workspace:prod-logs"
    );
    for id in ["ws_repo_1", "ws_unlisted"] {
        assert_eq!(
            policies.workspace_policy_of(&values.workspaces, id),
            WORKSPACE_DEFAULT_COMPATIBILITY
        );
    }
}

#[test]
fn a_bot_takes_its_own_policy_else_the_bots_default() {
    let mut values = values(&[]);
    for user in &mut values.users {
        user.policy = Some("member".into());
    }
    let bot = values
        .users
        .iter()
        .position(|u| u.bot.is_some())
        .expect("a bot");
    values.users[bot].policy = None;
    let access = |bots: Option<&str>| {
        let mut access = json!({"policies": {"member": {}, "reviewer": {}, "unattended": {}}});
        if let Some(bots) = bots {
            access["bots"] = json!(bots);
        }
        access.to_string()
    };
    let err = load_with(&values, Some(&access(None))).expect_err("a bot names no policy");
    assert!(err.contains("names no policy"), "{err}");
    let err = load_with(&values, Some(&access(Some("nobody")))).expect_err("unknown bots policy");
    assert!(err.contains("accessPolicies.bots"), "{err}");

    let policies = load_with(&values, Some(&access(Some("unattended")))).expect("loads");
    let unnamed = values.users[bot].clone();
    let policy = |entry, bot| policies.user_policy(entry, false, bot, UserRole::User);
    assert_eq!(policy(Some(&unnamed), true), Ok("unattended".into()));
    assert_eq!(policy(None, true), Ok("unattended".into()));
    let mut named = unnamed.clone();
    named.policy = Some("reviewer".into());
    assert_eq!(policy(Some(&named), true), Ok("reviewer".into()));
    assert!(policy(None, false).is_err(), "a person no entry lists");
}

#[test]
fn a_deprecated_secrets_word_still_loads() {
    let values = values(&[]);
    let access = json!({
        "policies": {"member": {"secrets": "network"}, "sealed": {"secrets": "none"}},
        "builtInAdmins": "member",
    });
    let mut values = values;
    for user in &mut values.users {
        user.policy = Some("member".into());
    }
    let policies = load_with(&values, Some(&access.to_string())).expect("loads");
    let secrets = |name| {
        policies
            .explain(name)
            .expect("policy")
            .into_iter()
            .find(|r| r.lever == "secrets")
            .map(|r| r.value)
    };
    assert_eq!(secrets("member").as_deref(), Some("task"));
    assert_eq!(secrets("sealed").as_deref(), Some("none"));
}

#[test]
fn a_loop_default_names_a_declared_policy_which_may_mix_isolation() {
    let mut values = values(&["grafana-prod"]);
    for user in &mut values.users {
        user.policy = Some("admin".into());
    }
    let with_default = |name: &str| {
        let mut policies: Json = serde_json::from_str(EXAMPLE_POLICIES).expect("JSON");
        policies["loopDefault"] = json!(name);
        policies.to_string()
    };
    let none = load_with(&values, Some(EXAMPLE_POLICIES)).expect("loads");
    assert_eq!(none.loop_default(), None);
    let loaded = load_with(&values, Some(&with_default("observe"))).expect("loads");
    assert_eq!(loaded.loop_default(), Some("observe"));
    let mixing = load_with(&values, Some(&with_default("admin"))).expect("a mixing default");
    assert_eq!(mixing.loop_default(), Some("admin"));
    assert!(
        mixing.check_placed("admin", "loop l1").is_err(),
        "a policy a LOOP.md names still may not mix"
    );

    let err = load_with(&values, Some(&with_default("nobody"))).expect_err("unknown");
    assert!(err.contains("`nobody`"), "{err}");
    assert!(err.contains("accessPolicies.loopDefault"), "{err}");
}

/// A Loop's Task meets a mixing `loopDefault` only through the profiles of
/// its Workspace's family.
#[test]
fn a_mixing_loop_default_meets_a_task_in_its_workspaces_family() {
    use moatless_access::{LeverKey, Names, Source, Today, Value, compile};

    let mut values = values(&["grafana-prod"]);
    for user in &mut values.users {
        user.policy = Some("admin".into());
    }
    for workspace in &mut values.workspaces.entries {
        if workspace.key == "prod-logs" {
            workspace.policy = Some("unattended-prod".into());
        }
    }
    let mut declared: Json = serde_json::from_str(EXAMPLE_POLICIES).expect("JSON");
    declared["policies"]["unattended"]["profiles"] = json!(["nonprod", "prod-observability"]);
    declared["policies"]["unattended"]["services"] = json!(["grafana", "grafana-prod"]);
    declared["policies"]["unattended"]["linear"] = json!("any");
    declared["policies"]["unattended"]["slack"] = json!("any");
    declared["policies"]["unattended-prod"] = json!({
        "profiles": ["prod-observability"],
        "services": ["grafana-prod"],
        "memory": ["task", "loop"],
        "delegate": {"depth": 0},
        "budget": {"turnMinutes": 30, "spendUsd": 10},
        "linear": ["INC", "OP", "SP"],
        "slack": ["agentops", "alerts-critical", "alerts-major", "alerts-minor", "infosec"],
    });
    declared["loopDefault"] = json!("unattended");
    let policies = load_with(&values, Some(&declared.to_string())).expect("loads");
    let named = |name: &str| policies.policies().named(name, "test").expect("declared");

    let task = |workspace: &str, profile: &str| {
        let workspace_policy =
            policies.workspace_policy_of(&values.workspaces, &format!("ws_{workspace}"));
        let family = policies.workspace_family(&workspace_policy, Some(profile));
        let default = policies
            .loop_default_in(family, "test")
            .expect("declared")
            .expect("resolves");
        let sources = [
            Source::policy("workspace", named(&workspace_policy)),
            Source::policy("loop", &default),
        ];
        compile(&sources, Today::Workspace(profile), |name| {
            values.profiles.facts(name)
        })
        .expect("compiles")
    };
    let trusted = task("nonprod-ops", "nonprod");
    assert_eq!(trusted.profile(), Some("nonprod"));
    assert!(!trusted.is_sealed());

    let sealed = task("prod-logs", "prod-observability");
    assert_eq!(sealed.profile(), Some("prod-observability"));
    let both = named("unattended")
        .levers()
        .meet(named("unattended-prod").levers());
    for key in LeverKey::all() {
        assert_eq!(sealed.levers().get(key), both.get(key), "{}", key.path());
    }
    let listed =
        |names: &[&str]| Value::Set(Names::Only(names.iter().map(ToString::to_string).collect()));
    assert_eq!(
        sealed.levers().get(LeverKey::Linear),
        &listed(&["INC", "OP", "SP"]),
        "`any` met with a list reaches the list"
    );
    assert_eq!(
        sealed.levers().get(LeverKey::Slack),
        &listed(&[
            "agentops",
            "alerts-critical",
            "alerts-major",
            "alerts-minor",
            "infosec"
        ])
    );
}
