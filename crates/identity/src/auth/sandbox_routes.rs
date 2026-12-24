//! The sandbox route table: the [`Operation`] each sandbox-reachable route
//! attempts. A route with no entry has none, and a gate refuses it.
//!
//! `route-coverage` in `tooling/arch-rules` holds [`ROUTES`] to every
//! operation in `openapi-specs.json` and every proxy route, so keep each entry
//! a `route(method, path, rule)` call with literal strings.

use Rule::{Memory, MemoryBody, Message, Op, Records, Task};
use axum::http::Method;
use moatless_access::{
    Area, MemoryScope, Operation, SecretScope, SourceControlCapability, SourceControlProxy, Target,
};

/// What an entry asks of the request it matched.
#[derive(Debug, Clone, Copy)]
enum Rule {
    /// [`Operation::ReadTask`] or [`Operation::DriveTask`] by method.
    Task,
    Op(Operation),
    /// [`Operation::Memory`] at the query's scope, writing by method.
    Memory,
    /// [`Operation::Memory`] written at the scope its JSON body names.
    MemoryBody,
    /// [`Operation::AnswerMessage`] on a message sent to the caller's own
    /// task; any other message's task is driven as `Other`.
    Message,
    /// [`Operation::Deployment`] in an area, writing by method.
    Records(Area),
}

/// One route: its method (`*` for any), its path as the router registers it,
/// and its rule.
#[derive(Debug)]
pub struct Route {
    method: &'static str,
    path: &'static str,
    rule: Rule,
}

const fn route(method: &'static str, path: &'static str, rule: Rule) -> Route {
    Route { method, path, rule }
}

/// Path prefixes that never carry a sandbox token and so have no entry: an
/// Artifact page's own token authenticates `/api/artifact-data`.
pub const EXEMPT: &[&str] = &["/api/artifact-data/"];

/// Every route a sandbox reaches the backend's HTTP surface by.
pub const ROUTES: &[Route] = &[
    route("POST", "/api/sandbox/v1/tasks/{task_id}/cleanup", Task),
    route("GET", "/api/sandbox/v1/tasks/{task_id}/files/list", Task),
    route("GET", "/api/sandbox/v1/tasks/{task_id}/files/read", Task),
    route(
        "POST",
        "/api/sandbox/v1/tasks/{task_id}/files/search-by-name",
        Task,
    ),
    route("GET", "/api/sandbox/v1/tasks/{task_id}/files/tree", Task),
    route("POST", "/api/sandbox/v1/tasks/{task_id}/files/write", Task),
    route("GET", "/api/sandbox/v1/tasks/{task_id}/live-status", Task),
    route("GET", "/api/sandbox/v1/tasks/{task_id}/logs", Task),
    route("POST", "/api/sandbox/v1/tasks/{task_id}/provision", Task),
    route("POST", "/api/sandbox/v1/tasks/{task_id}/redeploy", Task),
    route("POST", "/api/sandbox/v1/tasks/{task_id}/resize", Task),
    route("GET", "/api/sandbox/v1/tasks/{task_id}/resources", Task),
    route("POST", "/api/sandbox/v1/tasks/{task_id}/restart", Task),
    route("GET", "/api/sandbox/v1/tasks/{task_id}/status", Task),
    route("POST", "/api/sandbox/v1/tasks/{task_id}/stop", Task),
    route(
        "GET",
        "/api/v1/access-policies/{name}",
        Records(Area::Account),
    ),
    route("GET", "/api/v1/adapters", Records(Area::Adapters)),
    route(
        "POST",
        "/api/v1/adapters/forgejo/{host}/webhook",
        Records(Area::Adapters),
    ),
    route(
        "POST",
        "/api/v1/adapters/github/webhook",
        Records(Area::Adapters),
    ),
    route(
        "POST",
        "/api/v1/adapters/linear/webhook",
        Records(Area::Adapters),
    ),
    route("POST", "/api/v1/adapters/send", Op(Operation::Slack)),
    route(
        "POST",
        "/api/v1/adapters/slack/interactions",
        Records(Area::Adapters),
    ),
    route(
        "POST",
        "/api/v1/adapters/slack/webhook",
        Records(Area::Adapters),
    ),
    route(
        "POST",
        "/api/v1/admin/settings/codex/config",
        Op(Operation::Credential),
    ),
    route(
        "DELETE",
        "/api/v1/admin/settings/codex/config",
        Op(Operation::Credential),
    ),
    route("GET", "/api/v1/admin/memory", Records(Area::Admin)),
    route(
        "DELETE",
        "/api/v1/admin/memory/{entry_id}",
        Records(Area::Admin),
    ),
    route(
        "POST",
        "/api/v1/admin/users/{user_id}/provider-tokens/codex",
        Op(Operation::Credential),
    ),
    route(
        "GET",
        "/api/v1/admin/users/{user_id}/provider-tokens/{provider}",
        Op(Operation::BotCredential),
    ),
    route(
        "PUT",
        "/api/v1/admin/users/{user_id}/provider-tokens/{provider}",
        Op(Operation::BotCredential),
    ),
    route(
        "DELETE",
        "/api/v1/admin/users/{user_id}/provider-tokens/{provider}",
        Op(Operation::BotCredential),
    ),
    route("GET", "/api/v1/agents", Records(Area::Agents)),
    route(
        "GET",
        "/api/v1/artifacts/{artifact_id}",
        Records(Area::Artifacts),
    ),
    route(
        "GET",
        "/api/v1/artifacts/{artifact_id}/records",
        Records(Area::Artifacts),
    ),
    route(
        "POST",
        "/api/v1/artifacts/{artifact_id}/records",
        Records(Area::Artifacts),
    ),
    route(
        "PUT",
        "/api/v1/artifacts/{artifact_id}/visibility",
        Records(Area::Artifacts),
    ),
    route(
        "GET",
        "/api/v1/artifacts/{artifact_id}/{version}",
        Records(Area::Artifacts),
    ),
    route(
        "POST",
        "/api/v1/artifacts/{artifact_id}/{version}/fork",
        Records(Area::Artifacts),
    ),
    route(
        "POST",
        "/api/v1/auth/api-key/session",
        Op(Operation::Credential),
    ),
    route("GET", "/api/v1/auth/api-keys", Op(Operation::Credential)),
    route("POST", "/api/v1/auth/api-keys", Op(Operation::Credential)),
    route(
        "DELETE",
        "/api/v1/auth/api-keys/{key_id}",
        Op(Operation::Credential),
    ),
    route("POST", "/api/v1/auth/logout", Op(Operation::Credential)),
    route("POST", "/api/v1/auth/logout-all", Op(Operation::Credential)),
    route("GET", "/api/v1/auth/me", Records(Area::Account)),
    route("GET", "/api/v1/auth/mode", Op(Operation::Credential)),
    route(
        "POST",
        "/api/v1/auth/pairing-codes",
        Op(Operation::Credential),
    ),
    route("PUT", "/api/v1/auth/password", Op(Operation::Credential)),
    route(
        "POST",
        "/api/v1/auth/password/login",
        Op(Operation::Credential),
    ),
    route("GET", "/api/v1/auth/verify", Op(Operation::Credential)),
    route(
        "POST",
        "/api/v1/decisions/pick",
        Op(Operation::ThirdPartyModel),
    ),
    route("GET", "/api/v1/feature-flags", Records(Area::Account)),
    route("GET", "/api/v1/feedback", Records(Area::Feedback)),
    route("POST", "/api/v1/feedback", Records(Area::Feedback)),
    route(
        "PATCH",
        "/api/v1/feedback/{feedback_id}/status",
        Records(Area::Feedback),
    ),
    route(
        "POST",
        "/api/v1/github/external-events",
        Op(Operation::SourceControl(SourceControlProxy::GitHub)),
    ),
    route(
        "POST",
        "/api/v1/github/repos/{owner}/{repo}/issues/{number}/comments",
        Op(Operation::SourceControlWrite(
            SourceControlCapability::PullRequests,
        )),
    ),
    route(
        "POST",
        "/api/v1/github/repos/{owner}/{repo}/pulls",
        Op(Operation::SourceControlWrite(
            SourceControlCapability::PullRequests,
        )),
    ),
    route(
        "POST",
        "/api/v1/github/repos/{owner}/{repo}/pulls/{number}/bind",
        Op(Operation::SourceControlWrite(
            SourceControlCapability::PullRequests,
        )),
    ),
    route(
        "POST",
        "/api/v1/github/repos/{owner}/{repo}/pulls/{number}/comments/{comment_id}/replies",
        Op(Operation::SourceControlWrite(
            SourceControlCapability::PullRequests,
        )),
    ),
    route(
        "POST",
        "/api/v1/linear/graphql",
        Records(Area::Integrations),
    ),
    route(
        "GET",
        "/api/v1/linear/issues",
        Op(Operation::Linear { write: false }),
    ),
    route(
        "POST",
        "/api/v1/linear/issues",
        Op(Operation::Linear { write: true }),
    ),
    route(
        "GET",
        "/api/v1/linear/issues/{id}",
        Op(Operation::Linear { write: false }),
    ),
    route(
        "PATCH",
        "/api/v1/linear/issues/{id}",
        Op(Operation::Linear { write: true }),
    ),
    route(
        "POST",
        "/api/v1/linear/issues/{id}/comments",
        Op(Operation::Linear { write: true }),
    ),
    route(
        "POST",
        "/api/v1/linear/issues/{id}/labels",
        Op(Operation::Linear { write: true }),
    ),
    route(
        "POST",
        "/api/v1/linear/issues/{id}/relations",
        Op(Operation::Linear { write: true }),
    ),
    route(
        "GET",
        "/api/v1/linear/lookup",
        Op(Operation::Linear { write: false }),
    ),
    route("GET", "/api/v1/loops", Records(Area::Loops)),
    route("GET", "/api/v1/loops/{id}", Records(Area::Loops)),
    route("POST", "/api/v1/loops/{id}/run", Records(Area::Loops)),
    route("GET", "/api/v1/loops/{id}/tasks", Records(Area::Loops)),
    route("POST", "/api/v1/messages/{message_id}/reactions", Message),
    route(
        "DELETE",
        "/api/v1/messages/{message_id}/reactions/{emoji}",
        Message,
    ),
    route("POST", "/api/v1/messages/{message_id}/reply", Message),
    route("GET", "/api/v1/plugins", Records(Area::Plugins)),
    route("GET", "/api/v1/plugins/effective", Records(Area::Plugins)),
    route("GET", "/api/v1/plugins/{id}/skills", Records(Area::Plugins)),
    route("GET", "/api/v1/repositories", Records(Area::Repositories)),
    route("POST", "/api/v1/repositories", Records(Area::Repositories)),
    route(
        "GET",
        "/api/v1/repositories/owners/{provider}/{host}/{owner}",
        Records(Area::Repositories),
    ),
    route(
        "GET",
        "/api/v1/repositories/{repository_id}",
        Records(Area::Repositories),
    ),
    route(
        "PUT",
        "/api/v1/repositories/{repository_id}",
        Records(Area::Repositories),
    ),
    route(
        "DELETE",
        "/api/v1/repositories/{repository_id}",
        Records(Area::Repositories),
    ),
    route(
        "GET",
        "/api/v1/repositories/{repository_id}/pull-requests",
        Op(Operation::SourceControl(SourceControlProxy::PullRequests)),
    ),
    route(
        "POST",
        "/api/v1/repositories/{repository_id}/pull-requests",
        Op(Operation::SourceControlWrite(
            SourceControlCapability::PullRequests,
        )),
    ),
    route(
        "GET",
        "/api/v1/repositories/{repository_id}/pull-requests/{number}",
        Op(Operation::SourceControl(SourceControlProxy::PullRequests)),
    ),
    route(
        "PATCH",
        "/api/v1/repositories/{repository_id}/pull-requests/{number}",
        Op(Operation::SourceControlWrite(
            SourceControlCapability::PullRequests,
        )),
    ),
    route(
        "GET",
        "/api/v1/repositories/{repository_id}/pull-requests/{number}/checks",
        Op(Operation::SourceControl(SourceControlProxy::PullRequests)),
    ),
    route(
        "POST",
        "/api/v1/repositories/{repository_id}/pull-requests/{number}/comments",
        Op(Operation::SourceControlWrite(
            SourceControlCapability::PullRequests,
        )),
    ),
    route(
        "POST",
        "/api/v1/repositories/{repository_id}/sync-config",
        Records(Area::Repositories),
    ),
    route("GET", "/api/v1/secrets", Records(Area::Secrets)),
    route("PUT", "/api/v1/secrets", Records(Area::Secrets)),
    route("GET", "/api/v1/secrets/{id}", Records(Area::Secrets)),
    route("DELETE", "/api/v1/secrets/{id}", Records(Area::Secrets)),
    route("PATCH", "/api/v1/secrets/{id}", Records(Area::Secrets)),
    route(
        "GET",
        "/api/v1/settings/codex/config",
        Op(Operation::Credential),
    ),
    route(
        "PUT",
        "/api/v1/settings/codex/config",
        Op(Operation::Credential),
    ),
    route(
        "DELETE",
        "/api/v1/settings/codex/config",
        Op(Operation::Credential),
    ),
    route(
        "POST",
        "/api/v1/settings/codex/login/poll",
        Op(Operation::Credential),
    ),
    route(
        "POST",
        "/api/v1/settings/codex/login/start",
        Op(Operation::Credential),
    ),
    route(
        "GET",
        "/api/v1/settings/forgejo/config",
        Op(Operation::Credential),
    ),
    route(
        "DELETE",
        "/api/v1/settings/forgejo/config",
        Op(Operation::Credential),
    ),
    route(
        "GET",
        "/api/v1/settings/forgejo/instances",
        Records(Area::Account),
    ),
    route(
        "PUT",
        "/api/v1/settings/forgejo/pat",
        Op(Operation::Credential),
    ),
    route(
        "DELETE",
        "/api/v1/settings/forgejo/pat",
        Op(Operation::Credential),
    ),
    route(
        "GET",
        "/api/v1/settings/github/config",
        Op(Operation::Credential),
    ),
    route(
        "DELETE",
        "/api/v1/settings/github/config",
        Op(Operation::Credential),
    ),
    route(
        "PUT",
        "/api/v1/settings/github/pat",
        Op(Operation::Credential),
    ),
    route(
        "DELETE",
        "/api/v1/settings/github/pat",
        Op(Operation::Credential),
    ),
    route("GET", "/api/v1/tags", Records(Area::Tags)),
    route(
        "GET",
        "/api/v1/tasks",
        Op(Operation::ReadTask(Target::Other)),
    ),
    route("POST", "/api/v1/tasks", Op(Operation::CreateTask)),
    route("GET", "/api/v1/tasks/{task_id}", Task),
    route("DELETE", "/api/v1/tasks/{task_id}", Task),
    route("PATCH", "/api/v1/tasks/{task_id}", Task),
    // No route answers an Action request: only a person does, on T3's card.
    route("GET", "/api/v1/tasks/{task_id}/actions", Task),
    route("POST", "/api/v1/tasks/{task_id}/actions/requests", Task),
    route(
        "GET",
        "/api/v1/tasks/{task_id}/actions/requests/{request_id}",
        Task,
    ),
    route("GET", "/api/v1/tasks/{task_id}/artifacts", Task),
    route("POST", "/api/v1/tasks/{task_id}/artifacts", Task),
    route("GET", "/api/v1/tasks/{task_id}/bindings", Task),
    route("POST", "/api/v1/tasks/{task_id}/bindings", Task),
    route("POST", "/api/v1/tasks/{task_id}/cancel", Task),
    route("POST", "/api/v1/tasks/{task_id}/close", Task),
    route("GET", "/api/v1/tasks/{task_id}/collections", Memory),
    route(
        "GET",
        "/api/v1/tasks/{task_id}/collections/{name}/records",
        Memory,
    ),
    route(
        "POST",
        "/api/v1/tasks/{task_id}/collections/{name}/records",
        Memory,
    ),
    route("GET", "/api/v1/tasks/{task_id}/events/history", Task),
    route(
        "GET",
        "/api/v1/tasks/{task_id}/feedback",
        Records(Area::Feedback),
    ),
    route(
        "POST",
        "/api/v1/tasks/{task_id}/fork",
        Op(Operation::CreateTask),
    ),
    route("GET", "/api/v1/tasks/{task_id}/memory", Memory),
    route("POST", "/api/v1/tasks/{task_id}/memory/append", MemoryBody),
    route("POST", "/api/v1/tasks/{task_id}/memory/claim", MemoryBody),
    route("GET", "/api/v1/tasks/{task_id}/memory/entry", Memory),
    route("PUT", "/api/v1/tasks/{task_id}/memory/entry", MemoryBody),
    route("DELETE", "/api/v1/tasks/{task_id}/memory/entry", Memory),
    route("GET", "/api/v1/tasks/{task_id}/memory/log", Memory),
    route("POST", "/api/v1/tasks/{task_id}/memory/release", MemoryBody),
    route("GET", "/api/v1/tasks/{task_id}/memory/search", Memory),
    route("POST", "/api/v1/tasks/{task_id}/memory/verify", MemoryBody),
    route("GET", "/api/v1/tasks/{task_id}/messages", Task),
    route("POST", "/api/v1/tasks/{task_id}/messages", Task),
    route("GET", "/api/v1/tasks/{task_id}/output", Task),
    route("POST", "/api/v1/tasks/{task_id}/output", Task),
    route("POST", "/api/v1/tasks/{task_id}/reopen", Task),
    route("POST", "/api/v1/tasks/{task_id}/reply", Task),
    route("GET", "/api/v1/tasks/{task_id}/repositories", Task),
    route("POST", "/api/v1/tasks/{task_id}/repositories", Task),
    route("POST", "/api/v1/tasks/{task_id}/room", Task),
    route("POST", "/api/v1/tasks/{task_id}/settle", Task),
    route("POST", "/api/v1/tasks/{task_id}/start", Task),
    route("GET", "/api/v1/tasks/{task_id}/statistics", Task),
    route("POST", "/api/v1/tasks/{task_id}/stop", Task),
    route("PUT", "/api/v1/tasks/{task_id}/tags", Task),
    route("POST", "/api/v1/tasks/{task_id}/task-requests", Task),
    route(
        "POST",
        "/api/v1/tasks/{task_id}/task-requests/{request_id}/messages",
        Task,
    ),
    route("PUT", "/api/v1/tasks/{task_id}/ttl", Task),
    route("PUT", "/api/v1/tasks/{task_id}/visibility", Task),
    route("POST", "/api/v1/uploads", Records(Area::Uploads)),
    route("GET", "/api/v1/uploads/{file_id}", Records(Area::Uploads)),
    route("GET", "/api/v1/users", Records(Area::Users)),
    route(
        "GET",
        "/api/v1/users/by-id/{user_id}/provider-ids",
        Records(Area::Users),
    ),
    route(
        "POST",
        "/api/v1/users/{login}/dm",
        Op(Operation::DirectMessage),
    ),
    route(
        "PUT",
        "/api/v1/users/{login}/password",
        Op(Operation::Credential),
    ),
    route(
        "GET",
        "/api/v1/users/{login}/provider-ids",
        Records(Area::Users),
    ),
    route("GET", "/api/v1/workspaces", Records(Area::Workspaces)),
    route(
        "GET",
        "/api/v1/workspaces/{workspace_id}",
        Records(Area::Workspaces),
    ),
    route(
        "GET",
        "/api/v1/workspaces/{workspace_id}/credentials",
        Op(Operation::Credential),
    ),
    route(
        "PUT",
        "/api/v1/workspaces/{workspace_id}/credentials/{provider}",
        Op(Operation::Credential),
    ),
    route(
        "DELETE",
        "/api/v1/workspaces/{workspace_id}/credentials/{provider}",
        Op(Operation::Credential),
    ),
    route(
        "POST",
        "/api/v1/tasks/{task_id}/secret-requests",
        Records(Area::Secrets),
    ),
    route(
        "GET",
        "/api/v1/tasks/{task_id}/secrets",
        Records(Area::Secrets),
    ),
    route(
        "POST",
        "/api/v1/tasks/{task_id}/secrets/use",
        Op(Operation::Secret(SecretScope::Task)),
    ),
    route("GET", "/api/v1/events/stream", Records(Area::Events)),
    route("GET", "/api/orchestration/threads/{thread_id}", Task),
    route(
        "GET",
        "/api/orchestration/threads/{thread_id}/bounded",
        Task,
    ),
    route(
        "GET",
        "/api/orchestration/threads/{thread_id}/history",
        Task,
    ),
    route("GET", "/api/orchestration/scripts/{thread_id}", Task),
    route(
        "POST",
        "/api/orchestration/scripts/{thread_id}/{script_id}/run",
        Task,
    ),
    route(
        "POST",
        "/api/orchestration/scripts/{thread_id}/{script_id}",
        Task,
    ),
    route(
        "DELETE",
        "/api/orchestration/scripts/{thread_id}/{script_id}",
        Task,
    ),
    route(
        "*",
        "/git/{repository_id}/info/refs",
        Op(Operation::SourceControl(SourceControlProxy::Git)),
    ),
    route(
        "*",
        "/git/{repository_id}/git-upload-pack",
        Op(Operation::SourceControl(SourceControlProxy::Git)),
    ),
    route(
        "*",
        "/git/{repository_id}/git-receive-pack",
        Op(Operation::SourceControl(SourceControlProxy::Git)),
    ),
    route(
        "*",
        "/git/github/{owner}/{name}/info/refs",
        Op(Operation::SourceControl(SourceControlProxy::Git)),
    ),
    route(
        "*",
        "/git/github/{owner}/{name}/git-upload-pack",
        Op(Operation::SourceControl(SourceControlProxy::Git)),
    ),
    route(
        "*",
        "/git/github/{owner}/{name}/git-receive-pack",
        Op(Operation::SourceControl(SourceControlProxy::Git)),
    ),
    route(
        "*",
        "/git/forgejo/{host}/{owner}/{name}/info/refs",
        Op(Operation::SourceControl(SourceControlProxy::Git)),
    ),
    route(
        "*",
        "/git/forgejo/{host}/{owner}/{name}/git-upload-pack",
        Op(Operation::SourceControl(SourceControlProxy::Git)),
    ),
    route(
        "*",
        "/git/forgejo/{host}/{owner}/{name}/git-receive-pack",
        Op(Operation::SourceControl(SourceControlProxy::Git)),
    ),
    route(
        "*",
        "/git/gitlab/{host}/{*rest}",
        Op(Operation::SourceControl(SourceControlProxy::Git)),
    ),
    route(
        "*",
        "/github/{*rest}",
        Op(Operation::SourceControl(SourceControlProxy::GitHub)),
    ),
    route(
        "*",
        "/forgejo/{host}/{*rest}",
        Op(Operation::SourceControl(SourceControlProxy::Forgejo)),
    ),
    route("*", "/llm/anthropic/v1/messages", Op(Operation::Model)),
    route(
        "*",
        "/llm/anthropic/v1/messages/count_tokens",
        Op(Operation::Model),
    ),
    route("*", "/llm/openai/v1/responses", Op(Operation::Model)),
    route(
        "*",
        "/llm/openai/v1/responses/compact",
        Op(Operation::Model),
    ),
    route("*", "/llm/openai/v1/models", Op(Operation::Model)),
    route("*", "/llm/openai/v1/chat/completions", Op(Operation::Model)),
];

/// What a request's rule reads beyond its method and path, which the caller
/// fetches as [`lookups`] says.
pub struct Facts<'a> {
    pub query: Option<&'a str>,
    /// The JSON body, read only by a memory write that names its scope there.
    pub body: Option<&'a [u8]>,
    /// The task the message a `/messages/{id}` route names was sent to;
    /// `None` when it was not found or could not be read.
    pub message_task: Option<&'a str>,
    /// Whether a task id is one of the caller's Sandbox's Member tasks; the
    /// founding task's id is the Sandbox's.
    pub own: &'a dyn Fn(&str) -> bool,
}

/// What [`operation`] needs fetched for a request, beyond [`Facts::query`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Lookups<'a> {
    /// The task id a task route names, for [`Facts::own`].
    pub task: Option<&'a str>,
    /// The message id a `/messages/{id}` route names, for
    /// [`Facts::message_task`].
    pub message: Option<&'a str>,
    /// Whether the route reads [`Facts::body`].
    pub body: bool,
}

/// What `method` on `path` needs fetched before [`operation`] can name it.
pub fn lookups<'a>(method: &Method, path: &'a str) -> Lookups<'a> {
    let segments = segments(path);
    let Some(entry) = matched(method, &segments) else {
        return Lookups::default();
    };
    Lookups {
        task: task_of(entry.path, &segments),
        message: matches!(entry.rule, Message)
            .then(|| segments.get(3).copied())
            .flatten(),
        body: matches!(entry.rule, MemoryBody),
    }
}

/// The operation `method` on `path` attempts; `None` with no [`ROUTES`] entry.
///
/// A route on a task that is not [`Facts::own`] is that task's read or drive,
/// whatever its rule.
pub fn operation(method: &Method, path: &str, facts: &Facts<'_>) -> Option<Operation> {
    let segments = segments(path);
    let entry = matched(method, &segments)?;
    let write = !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    let on_task = |target| {
        if write {
            Operation::DriveTask(target)
        } else {
            Operation::ReadTask(target)
        }
    };
    if let Some(task) = task_of(entry.path, &segments)
        && !(facts.own)(task)
    {
        return Some(on_task(Target::Other));
    }
    Some(match entry.rule {
        Task => on_task(Target::Own),
        Op(operation) => operation,
        Memory => Operation::Memory {
            scope: query_scope(facts.query),
            write,
        },
        MemoryBody => Operation::Memory {
            scope: body_scope(facts.body),
            write,
        },
        Message => match facts.message_task {
            Some(task) if (facts.own)(task) => Operation::AnswerMessage,
            _ => Operation::DriveTask(Target::Other),
        },
        Records(area) => Operation::Deployment { area, write },
    })
}

fn segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

/// The entry with the most literal segments matching `method` on `segments`.
fn matched(method: &Method, segments: &[&str]) -> Option<&'static Route> {
    ROUTES
        .iter()
        .filter(|r| methods_match(r.method, method))
        .filter_map(|r| literals_matched(r.path, segments).map(|n| (n, r)))
        .max_by_key(|(n, _)| *n)
        .map(|(_, r)| r)
}

/// `HEAD` is served by a `GET` route.
fn methods_match(entry: &str, method: &Method) -> bool {
    entry == "*" || entry == method.as_str() || (entry == "GET" && *method == Method::HEAD)
}

/// How many literal segments `template` matched in `segments`, or `None` when
/// it does not match. `{name}` takes one segment and `{*name}` the rest, at
/// least one; the caller prefers the entry with the most literals.
fn literals_matched(template: &str, segments: &[&str]) -> Option<usize> {
    let mut literals = 0;
    let mut at = 0;
    for part in template.split('/').filter(|s| !s.is_empty()) {
        if part.starts_with("{*") {
            return (at < segments.len()).then_some(literals);
        }
        let segment = segments.get(at)?;
        if !part.starts_with('{') {
            if part != *segment {
                return None;
            }
            literals += 1;
        }
        at += 1;
    }
    (at == segments.len()).then_some(literals)
}

/// The task a task route names: the segment its template's first parameter
/// takes, under `/api/v1/tasks`, `/api/sandbox/v1/tasks` or a T3 thread or
/// Script route.
fn task_of<'a>(template: &str, segments: &[&'a str]) -> Option<&'a str> {
    let parts: Vec<&str> = template.split('/').filter(|s| !s.is_empty()).collect();
    let at = match parts.as_slice() {
        ["api", "v1", "tasks", p, ..] if p.starts_with('{') => 3,
        ["api", "sandbox", "v1", "tasks", p, ..] if p.starts_with('{') => 4,
        ["api", "orchestration", "scripts" | "threads", p, ..] if p.starts_with('{') => 3,
        _ => return None,
    };
    segments.get(at).copied()
}

/// The scope a memory read's query names, decoded as the handler's `Query`
/// decodes it, so `sc%6Fpe=global` is `Global`. Two `scope` keys, or a query
/// that does not decode, read as the widest.
fn query_scope(query: Option<&str>) -> MemoryScope {
    let Some(query) = query else {
        return memory_scope(None);
    };
    let Ok(pairs) = serde_urlencoded::from_str::<Vec<(String, String)>>(query) else {
        return MemoryScope::Global;
    };
    let mut named = pairs
        .iter()
        .filter(|(key, _)| key == "scope")
        .map(|(_, value)| value.as_str());
    match (named.next(), named.next()) {
        (one, None) => memory_scope(one),
        _ => MemoryScope::Global,
    }
}

/// The scope a memory write's JSON body names. A body that does not parse
/// reads as the widest scope; the handler refuses it anyway.
fn body_scope(body: Option<&[u8]>) -> MemoryScope {
    #[derive(serde::Deserialize)]
    struct Scoped {
        scope: Option<String>,
    }
    match body.map(serde_json::from_slice::<Scoped>) {
        None | Some(Ok(Scoped { scope: None })) => MemoryScope::Loop,
        Some(Ok(Scoped { scope: Some(scope) })) => memory_scope(Some(&scope)),
        Some(Err(_)) => MemoryScope::Global,
    }
}

/// The scope a request names; none reads as `Loop`, the scope the handler
/// falls back to.
fn memory_scope(named: Option<&str>) -> MemoryScope {
    match named {
        None | Some("loop") => MemoryScope::Loop,
        Some("task") => MemoryScope::Task,
        Some("workspace") => MemoryScope::Workspace,
        Some("repository") => MemoryScope::Repository,
        Some("user") => MemoryScope::User,
        // An unknown scope reads as the widest, rather than slip past as `Loop`.
        Some(_) => MemoryScope::Global,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_memory_query_scope_reads_as_the_handler_decodes_it() {
        assert_eq!(query_scope(Some("sc%6Fpe=global")), MemoryScope::Global);
        assert_eq!(query_scope(Some("scope=%67lobal")), MemoryScope::Global);
        assert_eq!(query_scope(Some("scope=task")), MemoryScope::Task);
        assert_eq!(
            query_scope(Some("scope=task&scope=global")),
            MemoryScope::Global,
            "two scope keys"
        );
        assert_eq!(query_scope(Some("limit=5")), MemoryScope::Loop);
        assert_eq!(query_scope(None), MemoryScope::Loop);
    }

    const OWN: &str = "sb-1";
    /// A Member task of `OWN`'s Sandbox, other than its founding task.
    const MEMBER: &str = "member-1";

    fn op(method: Method, path: &str) -> Option<Operation> {
        with_body(method, path, None)
    }

    /// `m1` was sent to `OWN`, `m-member` to `MEMBER` and `m2` to `t2`.
    fn with_body(method: Method, path: &str, body: Option<&str>) -> Option<Operation> {
        let (path, query) = path
            .split_once('?')
            .map_or((path, None), |(p, q)| (p, Some(q)));
        let message_task = match lookups(&method, path).message {
            Some("m1") => Some(OWN),
            Some("m-member") => Some(MEMBER),
            Some("m2") => Some("t2"),
            _ => None,
        };
        let own = |task: &str| task == OWN || task == MEMBER;
        let facts = Facts {
            query,
            body: body.map(str::as_bytes),
            message_task,
            own: &own,
        };
        operation(&method, path, &facts)
    }

    #[test]
    fn a_route_on_the_callers_own_task_is_about_the_task_itself() {
        for (method, path, want) in [
            (
                Method::GET,
                "/api/v1/tasks/sb-1",
                Operation::ReadTask(Target::Own),
            ),
            (
                Method::GET,
                "/api/v1/tasks/sb-1/messages",
                Operation::ReadTask(Target::Own),
            ),
            (
                Method::POST,
                "/api/v1/tasks/sb-1/artifacts",
                Operation::DriveTask(Target::Own),
            ),
            (
                Method::POST,
                "/api/v1/tasks/sb-1/stop",
                Operation::DriveTask(Target::Own),
            ),
            (
                Method::POST,
                "/api/v1/tasks/sb-1/output",
                Operation::DriveTask(Target::Own),
            ),
            (
                Method::PUT,
                "/api/v1/tasks/sb-1/tags",
                Operation::DriveTask(Target::Own),
            ),
            (
                Method::GET,
                "/api/sandbox/v1/tasks/sb-1/files/read",
                Operation::ReadTask(Target::Own),
            ),
            (
                Method::POST,
                "/api/sandbox/v1/tasks/sb-1/resize",
                Operation::DriveTask(Target::Own),
            ),
            (
                Method::POST,
                "/api/orchestration/scripts/sb-1/s1/run",
                Operation::DriveTask(Target::Own),
            ),
            (
                Method::POST,
                "/api/v1/messages/m1/reply",
                Operation::AnswerMessage,
            ),
            (
                Method::POST,
                "/api/v1/messages/m1/reactions",
                Operation::AnswerMessage,
            ),
        ] {
            assert_eq!(op(method.clone(), path), Some(want), "{method} {path}");
        }
    }

    #[test]
    fn another_task_or_a_new_one_is_not_about_the_task_itself() {
        for (method, path, want) in [
            (
                Method::GET,
                "/api/v1/tasks",
                Operation::ReadTask(Target::Other),
            ),
            (Method::POST, "/api/v1/tasks", Operation::CreateTask),
            (
                Method::POST,
                "/api/v1/tasks/sb-1/fork",
                Operation::CreateTask,
            ),
            (
                Method::GET,
                "/api/v1/tasks/t2",
                Operation::ReadTask(Target::Other),
            ),
            (
                Method::POST,
                "/api/v1/tasks/t2/messages",
                Operation::DriveTask(Target::Other),
            ),
            (
                Method::GET,
                "/api/v1/tasks/t2/memory",
                Operation::ReadTask(Target::Other),
            ),
            (
                Method::POST,
                "/api/sandbox/v1/tasks/t2/files/write",
                Operation::DriveTask(Target::Other),
            ),
            (
                Method::GET,
                "/api/orchestration/threads/t2/history",
                Operation::ReadTask(Target::Other),
            ),
            (
                Method::POST,
                "/api/v1/tasks/t2/fork",
                Operation::DriveTask(Target::Other),
            ),
        ] {
            assert_eq!(op(method.clone(), path), Some(want), "{method} {path}");
        }
    }

    #[test]
    fn memory_reads_its_scope_from_the_query() {
        for (path, scope) in [
            ("/api/v1/tasks/sb-1/memory", MemoryScope::Loop),
            ("/api/v1/tasks/sb-1/memory?scope=task", MemoryScope::Task),
            (
                "/api/v1/tasks/sb-1/memory/entry?key=k&scope=workspace",
                MemoryScope::Workspace,
            ),
            (
                "/api/v1/tasks/sb-1/memory/search?scope=global",
                MemoryScope::Global,
            ),
            (
                "/api/v1/tasks/sb-1/collections?scope=user",
                MemoryScope::User,
            ),
            ("/api/v1/tasks/sb-1/memory?scope=bogus", MemoryScope::Global),
        ] {
            assert_eq!(
                op(Method::GET, path),
                Some(Operation::Memory {
                    scope,
                    write: false
                }),
                "{path}"
            );
        }
    }

    #[test]
    fn a_memory_write_reads_its_scope_from_the_body() {
        for (method, path, body, scope) in [
            (Method::PUT, "entry", None, MemoryScope::Loop),
            (
                Method::PUT,
                "entry",
                Some(r#"{"key":"k"}"#),
                MemoryScope::Loop,
            ),
            (
                Method::PUT,
                "entry",
                Some(r#"{"key":"k","scope":"global"}"#),
                MemoryScope::Global,
            ),
            (
                Method::POST,
                "append",
                Some(r#"{"key":"k","scope":"workspace","text":"x"}"#),
                MemoryScope::Workspace,
            ),
            (
                Method::POST,
                "verify",
                Some(r#"{"key":"k","scope":"task"}"#),
                MemoryScope::Task,
            ),
            (
                Method::POST,
                "claim",
                Some(r#"{"key":"k","scope":"user"}"#),
                MemoryScope::User,
            ),
            (
                Method::POST,
                "release",
                Some(r#"{"key":"k","scope":"repository"}"#),
                MemoryScope::Repository,
            ),
            (Method::PUT, "entry", Some("not json"), MemoryScope::Global),
        ] {
            let path = format!("/api/v1/tasks/sb-1/memory/{path}");
            assert!(lookups(&method, &path).body, "{path}");
            // A query scope is not what the handler writes at.
            assert_eq!(
                with_body(method, &format!("{path}?scope=loop"), body),
                Some(Operation::Memory { scope, write: true }),
                "{path} {body:?}"
            );
        }
        assert!(!lookups(&Method::DELETE, "/api/v1/tasks/sb-1/memory/entry").body);
        assert_eq!(
            op(
                Method::DELETE,
                "/api/v1/tasks/sb-1/memory/entry?key=k&scope=global"
            ),
            Some(Operation::Memory {
                scope: MemoryScope::Global,
                write: true
            })
        );
    }

    #[test]
    fn a_member_task_of_the_sandbox_is_its_own() {
        assert_eq!(
            lookups(&Method::GET, "/api/v1/tasks/member-1/messages").task,
            Some(MEMBER)
        );
        for (method, path, want) in [
            (
                Method::GET,
                "/api/v1/tasks/member-1/messages",
                Operation::ReadTask(Target::Own),
            ),
            (
                Method::POST,
                "/api/sandbox/v1/tasks/member-1/files/write",
                Operation::DriveTask(Target::Own),
            ),
            (
                Method::GET,
                "/api/v1/tasks/member-1/memory?scope=task",
                Operation::Memory {
                    scope: MemoryScope::Task,
                    write: false,
                },
            ),
        ] {
            assert_eq!(op(method.clone(), path), Some(want), "{method} {path}");
        }
    }

    #[test]
    fn a_message_is_answered_only_on_the_callers_own_tasks() {
        assert_eq!(
            lookups(&Method::POST, "/api/v1/messages/m2/reply").message,
            Some("m2")
        );
        for (path, want) in [
            ("/api/v1/messages/m-member/reply", Operation::AnswerMessage),
            (
                "/api/v1/messages/m2/reply",
                Operation::DriveTask(Target::Other),
            ),
            (
                "/api/v1/messages/m2/reactions",
                Operation::DriveTask(Target::Other),
            ),
            (
                "/api/v1/messages/unknown/reply",
                Operation::DriveTask(Target::Other),
            ),
        ] {
            assert_eq!(op(Method::POST, path), Some(want), "{path}");
        }
        assert_eq!(
            op(Method::DELETE, "/api/v1/messages/m2/reactions/eyes"),
            Some(Operation::DriveTask(Target::Other))
        );
    }

    #[test]
    fn records_no_task_owns_name_their_area_and_whether_they_write() {
        for (method, path, area) in [
            (Method::GET, "/api/v1/users", Area::Users),
            (Method::GET, "/api/v1/loops/l1", Area::Loops),
            (Method::GET, "/api/v1/feedback", Area::Feedback),
            (Method::GET, "/api/v1/tasks/sb-1/feedback", Area::Feedback),
            (Method::POST, "/api/v1/feedback", Area::Feedback),
            (Method::GET, "/api/v1/secrets", Area::Secrets),
            (
                Method::POST,
                "/api/v1/tasks/sb-1/secret-requests",
                Area::Secrets,
            ),
            (Method::GET, "/api/v1/tasks/sb-1/secrets", Area::Secrets),
            (Method::GET, "/api/v1/workspaces/w1", Area::Workspaces),
            (Method::GET, "/api/v1/repositories", Area::Repositories),
            (Method::POST, "/api/v1/repositories", Area::Repositories),
            (Method::POST, "/api/v1/linear/graphql", Area::Integrations),
            (Method::GET, "/api/v1/auth/me", Area::Account),
            (
                Method::POST,
                "/api/v1/artifacts/a1/records",
                Area::Artifacts,
            ),
        ] {
            let want = Operation::Deployment {
                area,
                write: method != Method::GET,
            };
            assert_eq!(op(method.clone(), path), Some(want), "{method} {path}");
        }
    }

    #[test]
    fn a_proxy_route_matches_any_method_and_head_matches_get() {
        for (method, path, want) in [
            (
                Method::POST,
                "/git/r1/git-receive-pack",
                Operation::SourceControl(SourceControlProxy::Git),
            ),
            (
                Method::GET,
                "/github/repos/o/r/pulls",
                Operation::SourceControl(SourceControlProxy::GitHub),
            ),
            (Method::POST, "/llm/anthropic/v1/messages", Operation::Model),
            (
                Method::HEAD,
                "/api/v1/tasks/sb-1",
                Operation::ReadTask(Target::Own),
            ),
        ] {
            assert_eq!(op(method.clone(), path), Some(want), "{method} {path}");
        }
        assert_eq!(op(Method::GET, "/github"), None);
    }

    #[test]
    fn a_route_no_entry_names_has_no_operation() {
        for path in [
            "/api/v1/somewhere-new",
            "/metrics",
            "/api/orchestration/shell",
            "/ws",
            "/api/auth/websocket-ticket",
            "/api/v1/tasks/sb-1/nothing-here",
        ] {
            assert_eq!(op(Method::GET, path), None, "{path}");
        }
    }

    #[test]
    fn source_control_routes_and_credentials_keep_their_own_operation() {
        for (method, path, want) in [
            (
                Method::POST,
                "/api/v1/github/repos/o/r/pulls",
                Operation::SourceControlWrite(SourceControlCapability::PullRequests),
            ),
            (
                Method::POST,
                "/api/v1/github/external-events",
                Operation::SourceControl(SourceControlProxy::GitHub),
            ),
            (
                Method::POST,
                "/api/v1/repositories/r1/pull-requests",
                Operation::SourceControlWrite(SourceControlCapability::PullRequests),
            ),
            (
                Method::GET,
                "/api/v1/repositories/r1/pull-requests/7",
                Operation::SourceControl(SourceControlProxy::PullRequests),
            ),
            (
                Method::GET,
                "/api/v1/repositories/r1/pull-requests/7/checks",
                Operation::SourceControl(SourceControlProxy::PullRequests),
            ),
            (
                Method::POST,
                "/api/v1/decisions/pick",
                Operation::ThirdPartyModel,
            ),
            (
                Method::POST,
                "/api/v1/users/alice/dm",
                Operation::DirectMessage,
            ),
            (Method::POST, "/api/v1/adapters/send", Operation::Slack),
            (
                Method::GET,
                "/api/v1/linear/issues/SP-1",
                Operation::Linear { write: false },
            ),
            (
                Method::POST,
                "/api/v1/linear/issues/SP-1/comments",
                Operation::Linear { write: true },
            ),
            (
                Method::GET,
                "/api/v1/linear/lookup",
                Operation::Linear { write: false },
            ),
            (Method::POST, "/api/v1/auth/api-keys", Operation::Credential),
            (
                Method::PUT,
                "/api/v1/admin/users/bot/provider-tokens/forgejo",
                Operation::BotCredential,
            ),
            (
                Method::POST,
                "/api/v1/admin/users/bot/provider-tokens/codex",
                Operation::Credential,
            ),
            (
                Method::POST,
                "/api/v1/tasks/sb-1/secrets/use",
                Operation::Secret(SecretScope::Task),
            ),
            (
                Method::GET,
                "/api/v1/workspaces/w1/credentials",
                Operation::Credential,
            ),
        ] {
            assert_eq!(op(method.clone(), path), Some(want), "{method} {path}");
        }
    }
}
