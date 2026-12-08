//! Secret management commands (`moat secret ...`).

use std::fmt::Write as _;
use std::io::{IsTerminal, Read};

use clap::Subcommand;

use crate::client::{ClientError, MoatClient};
use crate::output;

#[derive(Subcommand)]
pub enum SecretAction {
    /// List secret metadata for a scope. In a sandbox with no `--scope`,
    /// lists this task's secrets: their keys and lifetimes, never values
    List {
        /// Secret scope: user or global; defaults to user outside a sandbox
        #[arg(long, short = 's')]
        scope: Option<String>,

        /// Scope ID (defaults to current user for user scope)
        #[arg(long)]
        scope_id: Option<String>,
    },

    /// Create or update a secret
    Set {
        /// Secret key (must match ^[A-Z_][A-Z0-9_]*$)
        key: String,

        /// Secret value (use "-" to read from stdin)
        #[arg(long, short = 'v')]
        value: Option<String>,

        /// Read the secret value from a file (handy for multi-line values)
        #[arg(long, conflicts_with = "value")]
        value_file: Option<String>,

        /// Secret scope: user or global
        #[arg(long, short = 's', default_value = "user")]
        scope: String,

        /// Scope ID (defaults to current user for user scope)
        #[arg(long)]
        scope_id: Option<String>,

        /// Target: agent, all, `all_servers`, backend, or server:{name}
        #[arg(long, short = 't', default_value = "agent")]
        target: String,

        /// Secret kind: env, `provider_token`, `runtime_file`, deployment
        #[arg(long, short = 'k', default_value = "env")]
        kind: String,

        /// Provider name (optional, for `provider_token` kind)
        #[arg(long)]
        provider: Option<String>,

        /// External reference (mutually exclusive with value)
        #[arg(long)]
        external_ref: Option<String>,

        /// Bind the secret to this host (repeatable), making it a network
        /// secret whose value the zone gateway puts into a request header to
        /// this host. Left out, an existing secret keeps its binding; given,
        /// it also resets `--method` and `--path`. A sandbox token cannot set it
        #[arg(long = "host", value_name = "HOST")]
        hosts: Vec<String>,

        /// Limit a network secret to this method (repeatable): GET, HEAD,
        /// POST, PUT, PATCH or DELETE
        #[arg(long = "method", value_name = "METHOD", conflicts_with = "clear_hosts")]
        methods: Vec<String>,

        /// Limit a network secret to this path prefix (repeatable), matched at
        /// a `/` boundary: `/v1/issues` admits `/v1/issues/7`, not `/v1/issuesx`
        #[arg(long = "path", value_name = "PATH", conflicts_with = "clear_hosts")]
        paths: Vec<String>,

        /// Remove every host, method and path, making a network secret a
        /// plain one again
        #[arg(long, conflicts_with = "hosts")]
        clear_hosts: bool,
    },

    /// Ask a person for a secret in this task's thread. They type it into a
    /// card the agent cannot read; the task is messaged once it is saved or
    /// declined. Use instead of asking for a secret in chat or on a page.
    /// A task secret never enters the environment: use it with `moat secret run`
    Request {
        /// Secret key (must match ^[A-Z_][A-Z0-9_]*$)
        key: String,

        /// Why the agent needs it, shown on the card
        #[arg(long, short = 'r')]
        reason: String,

        /// task saves it for this task only, deleted by its lifetime; user
        /// saves to the requester's own secrets; global needs an admin to
        /// answer
        #[arg(long, short = 's', default_value = "task")]
        scope: String,

        /// For a task secret, when it is deleted: once (on its first use),
        /// turn (when the turn that first uses it ends) or task (when the task
        /// settles or closes). Defaults to turn
        #[arg(long, short = 'l')]
        lifetime: Option<String>,

        /// A user or global secret's kind: env (default) or `runtime_file`. A
        /// task secret has none
        #[arg(long, short = 'k')]
        kind: Option<String>,

        /// The card's heading; defaults to the key
        #[arg(long)]
        label: Option<String>,

        /// Task to ask on; defaults to `$TASK_ID`
        #[arg(long)]
        task: Option<String>,
    },

    /// Run a command with this task's secrets in its environment only, then
    /// exit with its status. Each use is recorded and may delete the secret
    /// (see `request --lifetime`). The values are masked as `***` in its
    /// output, but an encoded, transformed or partial value is not caught:
    /// never print one
    Run {
        /// Task secret keys to pass, before `--`
        #[arg(required = true, value_name = "KEY")]
        keys: Vec<String>,

        /// The command and its arguments, after `--`
        #[arg(last = true, required = true, value_name = "COMMAND")]
        command: Vec<String>,
    },

    /// Print this sandbox's placeholder for a network secret, such as one
    /// saved during this turn. Send it only in a credential header, such as
    /// `Authorization`, to one of the secret's hosts
    Placeholder {
        /// Secret key
        key: String,
    },

    /// Get metadata for a secret by key
    Get {
        /// Secret key
        key: String,

        /// Secret scope: user or global
        #[arg(long, short = 's', default_value = "user")]
        scope: String,

        /// Scope ID (defaults to current user for user scope)
        #[arg(long)]
        scope_id: Option<String>,

        /// Target to match (defaults to any)
        #[arg(long, short = 't')]
        target: Option<String>,
    },

    /// Remove a secret by key
    Remove {
        /// Secret key to remove
        key: String,

        /// Secret scope: user or global
        #[arg(long, short = 's', default_value = "user")]
        scope: String,

        /// Scope ID (defaults to current user for user scope)
        #[arg(long)]
        scope_id: Option<String>,

        /// Target to match (required if multiple secrets share the same key)
        #[arg(long, short = 't')]
        target: Option<String>,
    },

    /// Disable a secret (skipped during resolution; keeps its value)
    Disable {
        /// Secret key to disable
        key: String,

        /// Secret scope: user or global
        #[arg(long, short = 's', default_value = "user")]
        scope: String,

        /// Scope ID (defaults to current user for user scope)
        #[arg(long)]
        scope_id: Option<String>,

        /// Target to match (required if multiple secrets share the same key)
        #[arg(long, short = 't')]
        target: Option<String>,
    },

    /// Enable a previously disabled secret
    Enable {
        /// Secret key to enable
        key: String,

        /// Secret scope: user or global
        #[arg(long, short = 's', default_value = "user")]
        scope: String,

        /// Scope ID (defaults to current user for user scope)
        #[arg(long)]
        scope_id: Option<String>,

        /// Target to match (required if multiple secrets share the same key)
        #[arg(long, short = 't')]
        target: Option<String>,
    },
}

/// `task_id` is the sandbox's own Task, the default for `request --task`,
/// and the Task whose secrets `run` and a scope-less `list` reach.
pub async fn run(
    client: &MoatClient,
    action: SecretAction,
    json: bool,
    task_id: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let listed = match action {
        SecretAction::Run { keys, command } => {
            return super::secret_run::run(client, task_id, &keys, &command).await;
        }
        SecretAction::List { scope, scope_id } => match (scope, task_id) {
            (None, Some(task_id)) => list_task_secrets(client, task_id, json).await,
            (scope, _) => {
                let scope = scope.as_deref().unwrap_or("user");
                list_secrets(client, scope, scope_id.as_deref(), json).await
            }
        },
        SecretAction::Request {
            key,
            reason,
            scope,
            lifetime,
            kind,
            label,
            task,
        } => {
            request_secret(
                client,
                SecretRequestArgs {
                    key: &key,
                    reason: &reason,
                    scope: &scope,
                    lifetime: lifetime.as_deref(),
                    kind: kind.as_deref(),
                    label: label.as_deref(),
                    task: task.or_else(|| task_id.map(str::to_string)),
                },
                json,
            )
            .await
        }
        SecretAction::Placeholder { key } => placeholder(client, &key, json).await,
        SecretAction::Set {
            key,
            value,
            value_file,
            scope,
            scope_id,
            target,
            kind,
            provider,
            external_ref,
            hosts,
            methods,
            paths,
            clear_hosts,
        } => {
            set_secret(
                client,
                &key,
                value,
                value_file.as_deref(),
                &scope,
                scope_id.as_deref(),
                &target,
                &kind,
                provider.as_deref(),
                external_ref.as_deref(),
                BindingChange::from_flags(hosts, methods, paths, clear_hosts),
                json,
            )
            .await
        }
        SecretAction::Get {
            key,
            scope,
            scope_id,
            target,
        } => {
            get_secret(
                client,
                &key,
                &scope,
                scope_id.as_deref(),
                target.as_deref(),
                json,
            )
            .await
        }
        SecretAction::Remove {
            key,
            scope,
            scope_id,
            target,
        } => {
            remove_secret(
                client,
                &key,
                &scope,
                scope_id.as_deref(),
                target.as_deref(),
                json,
            )
            .await
        }
        SecretAction::Disable {
            key,
            scope,
            scope_id,
            target,
        } => {
            set_enabled(
                client,
                &key,
                &scope,
                scope_id.as_deref(),
                target.as_deref(),
                false,
                json,
            )
            .await
        }
        SecretAction::Enable {
            key,
            scope,
            scope_id,
            target,
        } => {
            set_enabled(
                client,
                &key,
                &scope,
                scope_id.as_deref(),
                target.as_deref(),
                true,
                json,
            )
            .await
        }
    };
    Ok(listed?)
}

async fn list_task_secrets(
    client: &MoatClient,
    task_id: &str,
    json: bool,
) -> Result<(), ClientError> {
    let resp = client
        .raw_get(&format!("/api/v1/tasks/{task_id}/secrets"))
        .await?;
    if json {
        output::print_json_typed(&resp);
        return Ok(());
    }
    let empty = vec![];
    let secrets = resp.as_array().unwrap_or(&empty);
    if secrets.is_empty() {
        println!("This task has no secrets. Ask for one with `moat secret request`.");
        return Ok(());
    }
    let field = |s: &serde_json::Value, name: &str| match s.get(name) {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => "-".to_string(),
    };
    let rows: Vec<Vec<String>> = secrets
        .iter()
        .map(|s| {
            vec![
                field(s, "key"),
                field(s, "lifetime"),
                field(s, "uses"),
                field(s, "firstUsedTurn"),
            ]
        })
        .collect();
    output::print_table(&["KEY", "LIFETIME", "USES", "FIRST USED IN TURN"], &rows);
    Ok(())
}

async fn list_secrets(
    client: &MoatClient,
    scope: &str,
    scope_id: Option<&str>,
    json: bool,
) -> Result<(), ClientError> {
    validate_scope(scope)?;

    let mut path = format!("/api/v1/secrets?scope={scope}");
    if let Some(id) = scope_id {
        let _ = write!(path, "&scopeId={id}");
    }

    let resp = client.raw_get(&path).await?;

    if json {
        output::print_json_typed(&resp);
    } else {
        let empty = vec![];
        let secrets = resp.as_array().unwrap_or(&empty);
        if secrets.is_empty() {
            println!("No secrets found.");
            return Ok(());
        }

        let headers = &[
            "KEY", "TARGET", "KIND", "SOURCE", "STATE", "HOSTS", "UPDATED",
        ];
        let rows: Vec<Vec<String>> = secrets
            .iter()
            .map(|s| {
                vec![
                    s.get("key")
                        .and_then(|v| v.as_str())
                        .unwrap_or("-")
                        .to_string(),
                    s.get("target")
                        .and_then(|v| v.as_str())
                        .unwrap_or("-")
                        .to_string(),
                    s.get("kind")
                        .and_then(|v| v.as_str())
                        .unwrap_or("-")
                        .to_string(),
                    s.get("source")
                        .and_then(|v| v.as_str())
                        .unwrap_or("-")
                        .to_string(),
                    match s.get("enabled").and_then(serde_json::Value::as_bool) {
                        Some(false) => "disabled".to_string(),
                        _ => "enabled".to_string(),
                    },
                    allowed_hosts(s).unwrap_or_else(|| "-".to_string()),
                    format_timestamp(s.get("updatedAt").and_then(|v| v.as_str())),
                ]
            })
            .collect();

        output::print_table(headers, &rows);
    }

    Ok(())
}

/// What `set` sends as the secret's `allowedHosts`, `allowedMethods` and
/// `allowedPaths`; `None` keeps the existing list.
#[derive(Debug, PartialEq, Eq)]
struct BindingChange {
    hosts: Option<Vec<String>>,
    methods: Option<Vec<String>>,
    paths: Option<Vec<String>>,
}

impl BindingChange {
    fn from_flags(
        hosts: Vec<String>,
        methods: Vec<String>,
        paths: Vec<String>,
        clear: bool,
    ) -> Self {
        if clear {
            return Self {
                hosts: Some(Vec::new()),
                methods: Some(Vec::new()),
                paths: Some(Vec::new()),
            };
        }
        // New hosts replace the whole binding, so a narrower one never
        // carries over to them unseen.
        let rebinds = !hosts.is_empty();
        let given = |list: Vec<String>| (rebinds || !list.is_empty()).then_some(list);
        Self {
            methods: given(methods),
            paths: given(paths),
            hosts: rebinds.then_some(hosts),
        }
    }

    fn write_into(self, body: &mut serde_json::Value) {
        for (field, list) in [
            ("allowedHosts", self.hosts),
            ("allowedMethods", self.methods),
            ("allowedPaths", self.paths),
        ] {
            if let Some(list) = list {
                body[field] = serde_json::json!(list);
            }
        }
    }
}

#[expect(clippy::too_many_arguments, reason = "one argument per CLI flag")]
async fn set_secret(
    client: &MoatClient,
    key: &str,
    value: Option<String>,
    value_file: Option<&str>,
    scope: &str,
    scope_id: Option<&str>,
    target: &str,
    kind: &str,
    provider: Option<&str>,
    external_ref: Option<&str>,
    binding: BindingChange,
    json: bool,
) -> Result<(), ClientError> {
    validate_scope(scope)?;

    let resolved_value = match value_file {
        Some(path) => Some(read_value_file(path)?),
        None => read_value(value)?,
    };

    if resolved_value.is_none() && external_ref.is_none() {
        return Err(ClientError::Other(
            "Either --value or --external-ref is required".into(),
        ));
    }
    if resolved_value.is_some() && external_ref.is_some() {
        return Err(ClientError::Other(
            "--value and --external-ref are mutually exclusive".into(),
        ));
    }

    let mut body = serde_json::json!({
        "scope": scope,
        "key": key,
        "kind": kind,
        "target": target,
    });

    if let Some(id) = scope_id {
        body["scopeId"] = serde_json::Value::String(id.to_string());
    }
    if let Some(v) = resolved_value {
        body["value"] = serde_json::Value::String(v);
    }
    if let Some(r) = external_ref {
        body["externalRef"] = serde_json::Value::String(r.to_string());
    }
    if let Some(p) = provider {
        body["provider"] = serde_json::Value::String(p.to_string());
    }
    binding.write_into(&mut body);

    let resp = client.raw_put("/api/v1/secrets", &body).await?;

    output::emit(json, &resp, || {
        println!("Secret {key} saved (scope: {scope}, target: {target})");
    });

    Ok(())
}

struct SecretRequestArgs<'a> {
    key: &'a str,
    reason: &'a str,
    scope: &'a str,
    lifetime: Option<&'a str>,
    kind: Option<&'a str>,
    label: Option<&'a str>,
    task: Option<String>,
}

async fn request_secret(
    client: &MoatClient,
    args: SecretRequestArgs<'_>,
    json: bool,
) -> Result<(), ClientError> {
    if !matches!(args.scope, "task" | "user" | "global") {
        return Err(ClientError::Other(format!(
            "Invalid scope '{}'. Must be task, user or global",
            args.scope
        )));
    }
    if args.scope == "task" && args.kind.is_some() {
        return Err(ClientError::Other(
            "A task secret has no kind; drop --kind, or ask with --scope user".into(),
        ));
    }
    let task_id = args
        .task
        .ok_or_else(|| ClientError::Other("--task is required outside a sandbox".into()))?;
    let mut body = serde_json::json!({
        "key": args.key,
        "scope": args.scope,
        "reason": args.reason,
    });
    if let Some(kind) = args.kind {
        body["kind"] = serde_json::Value::String(kind.to_string());
    }
    if let Some(label) = args.label {
        body["label"] = serde_json::Value::String(label.to_string());
    }
    if let Some(lifetime) = args.lifetime {
        body["lifetime"] = serde_json::Value::String(lifetime.to_string());
    }
    let resp = client
        .raw_post(&format!("/api/v1/tasks/{task_id}/secret-requests"), &body)
        .await?;
    output::emit(json, &resp, || {
        println!(
            "Asked for {} in the thread. You get a message when it is saved or declined; \
             end your turn rather than waiting.",
            args.key
        );
    });
    Ok(())
}

async fn placeholder(client: &MoatClient, key: &str, json: bool) -> Result<(), ClientError> {
    let resp = client
        .raw_get(&format!("/api/v1/secrets/{key}/placeholder"))
        .await?;
    output::emit(json, &resp, || {
        let get = |field: &str| resp.get(field).and_then(|v| v.as_str()).unwrap_or("-");
        println!("{}", get("placeholder"));
        if let Some(hosts) = allowed_hosts(&resp) {
            eprintln!(
                "Works only in Authorization, X-Api-Key, Api-Key, Private-Token or X-Goog-Api-Key to: {hosts}"
            );
        }
    });
    Ok(())
}

async fn get_secret(
    client: &MoatClient,
    key: &str,
    scope: &str,
    scope_id: Option<&str>,
    target: Option<&str>,
    json: bool,
) -> Result<(), ClientError> {
    let secrets = find_secrets_by_key(client, key, scope, scope_id, target).await?;

    if secrets.is_empty() {
        return Err(ClientError::Other(format!("Secret '{key}' not found")));
    }

    if json {
        if secrets.len() == 1 {
            output::print_json_typed(&secrets[0]);
        } else {
            output::print_json_typed(&secrets);
        }
    } else {
        for secret in &secrets {
            print_secret_detail(secret);
            if secrets.len() > 1 {
                println!();
            }
        }
    }

    Ok(())
}

async fn remove_secret(
    client: &MoatClient,
    key: &str,
    scope: &str,
    scope_id: Option<&str>,
    target: Option<&str>,
    json: bool,
) -> Result<(), ClientError> {
    let secrets = find_secrets_by_key(client, key, scope, scope_id, target).await?;

    if secrets.is_empty() {
        return Err(ClientError::Other(format!("Secret '{key}' not found")));
    }

    if secrets.len() > 1 && target.is_none() {
        let targets: Vec<&str> = secrets
            .iter()
            .filter_map(|s| s.get("target").and_then(|v| v.as_str()))
            .collect();
        return Err(ClientError::Other(format!(
            "Multiple secrets match key '{key}' with targets: {}. Use --target to specify.",
            targets.join(", ")
        )));
    }

    let secret = &secrets[0];
    let id = secret
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ClientError::Other("Secret missing id".into()))?;

    let resp = client.raw_delete(&format!("/api/v1/secrets/{id}")).await?;

    output::emit(json, &resp, || println!("Secret {key} removed"));

    Ok(())
}

/// Toggle a secret's `enabled` flag via PATCH without touching its value.
async fn set_enabled(
    client: &MoatClient,
    key: &str,
    scope: &str,
    scope_id: Option<&str>,
    target: Option<&str>,
    enabled: bool,
    json: bool,
) -> Result<(), ClientError> {
    let secrets = find_secrets_by_key(client, key, scope, scope_id, target).await?;

    if secrets.is_empty() {
        return Err(ClientError::Other(format!("Secret '{key}' not found")));
    }

    if secrets.len() > 1 && target.is_none() {
        let targets: Vec<&str> = secrets
            .iter()
            .filter_map(|s| s.get("target").and_then(|v| v.as_str()))
            .collect();
        return Err(ClientError::Other(format!(
            "Multiple secrets match key '{key}' with targets: {}. Use --target to specify.",
            targets.join(", ")
        )));
    }

    let secret = &secrets[0];
    let id = secret
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ClientError::Other("Secret missing id".into()))?;

    let resp = client
        .raw_patch(
            &format!("/api/v1/secrets/{id}"),
            &serde_json::json!({ "enabled": enabled }),
        )
        .await?;

    output::emit(json, &resp, || {
        let state = if enabled { "enabled" } else { "disabled" };
        println!("Secret {key} {state}");
    });

    Ok(())
}

// Helper functions

fn validate_scope(scope: &str) -> Result<(), ClientError> {
    match scope {
        "user" | "global" => Ok(()),
        other => Err(ClientError::Other(format!(
            "Invalid scope '{other}'. Must be one of: user, global"
        ))),
    }
}

fn read_value(value: Option<String>) -> Result<Option<String>, ClientError> {
    match value.as_deref() {
        Some("-") => {
            if std::io::stdin().is_terminal() {
                return Err(ClientError::Other(
                    "Cannot read from stdin in interactive mode. Pipe input or use --value directly.".into(),
                ));
            }
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| ClientError::Other(format!("Failed to read from stdin: {e}")))?;
            Ok(Some(buf.trim_end_matches('\n').to_string()))
        }
        Some(v) => Ok(Some(v.to_string())),
        None => Ok(None),
    }
}

fn read_value_file(path: &str) -> Result<String, ClientError> {
    let contents = std::fs::read_to_string(path)
        .map_err(|e| ClientError::Other(format!("Failed to read value file '{path}': {e}")))?;
    Ok(contents.trim_end_matches('\n').to_string())
}

async fn find_secrets_by_key(
    client: &MoatClient,
    key: &str,
    scope: &str,
    scope_id: Option<&str>,
    target: Option<&str>,
) -> Result<Vec<serde_json::Value>, ClientError> {
    validate_scope(scope)?;

    let mut path = format!("/api/v1/secrets?scope={scope}");
    if let Some(id) = scope_id {
        let _ = write!(path, "&scopeId={id}");
    }

    let resp = client.raw_get(&path).await?;
    let empty = vec![];
    let secrets = resp.as_array().unwrap_or(&empty);

    let filtered: Vec<serde_json::Value> = secrets
        .iter()
        .filter(|s| {
            let key_matches = s.get("key").and_then(|v| v.as_str()) == Some(key);
            let target_matches = match target {
                Some(t) => s.get("target").and_then(|v| v.as_str()) == Some(t),
                None => true,
            };
            key_matches && target_matches
        })
        .cloned()
        .collect();

    Ok(filtered)
}

fn print_secret_detail(secret: &serde_json::Value) {
    let get_str = |key: &str| -> &str { secret.get(key).and_then(|v| v.as_str()).unwrap_or("-") };

    println!("ID:         {}", get_str("id"));
    println!("Key:        {}", get_str("key"));
    println!("Scope:      {}", get_str("scopeType"));
    if let Some(scope_id) = secret.get("scopeId").and_then(|v| v.as_str()) {
        println!("Scope ID:   {scope_id}");
    }
    println!("Target:     {}", get_str("target"));
    println!("Kind:       {}", get_str("kind"));
    if let Some(provider) = secret.get("provider").and_then(|v| v.as_str()) {
        println!("Provider:   {provider}");
    }
    println!("Source:     {}", get_str("source"));
    if let Some(hosts) = allowed_hosts(secret) {
        println!("Hosts:      {hosts}");
    }
    if let Some(methods) = joined(secret, "allowedMethods") {
        println!("Methods:    {methods}");
    }
    if let Some(paths) = joined(secret, "allowedPaths") {
        println!("Paths:      {paths}");
    }
    println!(
        "State:      {}",
        match secret.get("enabled").and_then(serde_json::Value::as_bool) {
            Some(false) => "disabled",
            _ => "enabled",
        }
    );
    println!(
        "Version:    {}",
        secret
            .get("version")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0)
    );
    println!(
        "Updated:    {}",
        format_timestamp(secret.get("updatedAt").and_then(|v| v.as_str()))
    );
    if let Some(last_used) = secret.get("lastUsedAt").and_then(|v| v.as_str()) {
        println!("Last used:  {}", format_timestamp(Some(last_used)));
    }
}

/// The secret's `allowedHosts`, comma-separated, or `None` for a plain secret.
fn allowed_hosts(secret: &serde_json::Value) -> Option<String> {
    joined(secret, "allowedHosts")
}

/// The string list `field` of `secret`, comma-separated, or `None` when empty.
fn joined(secret: &serde_json::Value, field: &str) -> Option<String> {
    let items: Vec<&str> = secret
        .get(field)?
        .as_array()?
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    (!items.is_empty()).then(|| items.join(","))
}

fn format_timestamp(ts: Option<&str>) -> String {
    ts.map_or_else(
        || "-".to_string(),
        |s| {
            if s.len() > 19 {
                s[..19].replace('T', " ")
            } else {
                s.to_string()
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn new_hosts_replace_the_methods_and_paths_too() {
        let change = BindingChange::from_flags(
            strings(&["api.x.com"]),
            Vec::new(),
            strings(&["/v1"]),
            false,
        );
        assert_eq!(
            change,
            BindingChange {
                hosts: Some(strings(&["api.x.com"])),
                methods: Some(Vec::new()),
                paths: Some(strings(&["/v1"])),
            }
        );
    }

    #[test]
    fn methods_alone_keep_the_hosts_and_paths() {
        let change = BindingChange::from_flags(Vec::new(), strings(&["POST"]), Vec::new(), false);
        assert_eq!(
            change,
            BindingChange {
                hosts: None,
                methods: Some(strings(&["POST"])),
                paths: None,
            }
        );
        let mut body = serde_json::json!({});
        change.write_into(&mut body);
        assert_eq!(body, serde_json::json!({"allowedMethods": ["POST"]}));
    }

    #[test]
    fn clearing_hosts_clears_methods_and_paths() {
        let change = BindingChange::from_flags(Vec::new(), Vec::new(), Vec::new(), true);
        let mut body = serde_json::json!({});
        change.write_into(&mut body);
        assert_eq!(
            body,
            serde_json::json!({"allowedHosts": [], "allowedMethods": [], "allowedPaths": []})
        );
    }
}
