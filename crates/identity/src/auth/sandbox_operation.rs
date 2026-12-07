//! The [`Operation`] a sandbox-token request on the REST surface attempts.
//!
//! A path-prefix reading, enough for the sealed lockdown. The S3 route table
//! replaces it with one entry per registered route.

use axum::http::Method;
use moatless_access::{Area, MemoryScope, Operation, SourceControlProxy, Target};

/// The operation `method` on `path` attempts; `None` for a route this
/// reading has no entry for. `query` is the raw query string, read only for a
/// memory scope; `own` names the caller's Sandbox, whose id its founding task
/// takes.
pub(super) fn operation(
    method: &Method,
    path: &str,
    query: Option<&str>,
    own: &str,
) -> Option<Operation> {
    if super::sandbox_scope::refused(method, path) {
        return Some(Operation::Credential);
    }
    let read = matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    let target = |id: &str| {
        if id == own {
            Target::Own
        } else {
            Target::Other
        }
    };
    let on_task = |id: &str| {
        if read {
            Operation::ReadTask(target(id))
        } else {
            Operation::DriveTask(target(id))
        }
    };
    let deployment = |area| Operation::Deployment { area, write: !read };
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    Some(match segments.as_slice() {
        ["api", "v1", "tasks"] if read => Operation::ReadTask(Target::Other),
        ["api", "v1", "tasks"] => Operation::CreateTask,
        ["api", "v1", "tasks", id, rest @ ..] if target(id) == Target::Own => match rest {
            ["fork"] => Operation::CreateTask,
            ["feedback"] => deployment(Area::Feedback),
            ["secret-requests", ..] => deployment(Area::Secrets),
            ["memory" | "collections", ..] => Operation::Memory {
                scope: memory_scope(query),
                write: !read,
            },
            _ => on_task(id),
        },
        ["api", "v1", "tasks", id, ..]
        | ["api", "sandbox", "v1", "tasks", id, ..]
        | ["api", "orchestration", "scripts" | "threads", id, ..] => on_task(id),
        ["api", "v1", "messages", _, "reply" | "reactions", ..] => Operation::AnswerMessage,
        ["api", "v1", "users", _, "dm"] if !read => Operation::DirectMessage,
        ["api", "v1", "adapters", "send"] if !read => Operation::DirectMessage,
        ["api", "v1", "decisions", ..] => Operation::ThirdPartyModel,
        ["api", "v1", "github", ..] => Operation::SourceControl(SourceControlProxy::GitHub),
        ["api", "v1", "repositories", _, "pull-requests", ..] => {
            Operation::SourceControl(SourceControlProxy::PullRequests)
        }
        ["api", "v1", area, ..] => deployment(self::area(area)?),
        _ => return None,
    })
}

/// The scope a memory or collection request names in its query. A write's
/// scope travels in its body, so a write without one reads as `Loop`, the
/// scope the handler falls back to.
fn memory_scope(query: Option<&str>) -> MemoryScope {
    let named = query
        .into_iter()
        .flat_map(|q| q.split('&'))
        .find_map(|pair| pair.strip_prefix("scope="));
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

fn area(segment: &str) -> Option<Area> {
    Some(match segment {
        "users" | "user" => Area::Users,
        "loops" => Area::Loops,
        "workspaces" => Area::Workspaces,
        "repositories" | "repos" => Area::Repositories,
        "secrets" => Area::Secrets,
        "feedback" => Area::Feedback,
        "plugins" => Area::Plugins,
        "adapters" | "channels" => Area::Adapters,
        "linear" => Area::Integrations,
        "tags" => Area::Tags,
        "agents" => Area::Agents,
        "uploads" => Area::Uploads,
        "artifacts" => Area::Artifacts,
        "events" => Area::Events,
        "auth" | "version" | "settings" => Area::Account,
        "admin" => Area::Admin,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: &str = "sb-1";

    fn op(method: Method, path: &str) -> Option<Operation> {
        let (path, query) = path
            .split_once('?')
            .map_or((path, None), |(p, q)| (p, Some(q)));
        operation(&method, path, query, OWN)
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
                Method::POST,
                "/api/orchestration/threads/t2/x",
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
        assert_eq!(
            op(Method::PUT, "/api/v1/tasks/sb-1/memory/entry"),
            Some(Operation::Memory {
                scope: MemoryScope::Loop,
                write: true
            })
        );
    }

    #[test]
    fn records_no_task_owns_name_their_area_and_whether_they_write() {
        for (method, path, area) in [
            (Method::GET, "/api/v1/users", Area::Users),
            (Method::GET, "/api/v1/loops/l1", Area::Loops),
            (Method::GET, "/api/v1/feedback", Area::Feedback),
            (Method::POST, "/api/v1/tasks/sb-1/feedback", Area::Feedback),
            (Method::GET, "/api/v1/secrets", Area::Secrets),
            (Method::GET, "/api/v1/secrets/K/placeholder", Area::Secrets),
            (
                Method::POST,
                "/api/v1/tasks/sb-1/secret-requests",
                Area::Secrets,
            ),
            (Method::GET, "/api/v1/workspaces/w1", Area::Workspaces),
            (Method::GET, "/api/v1/repositories", Area::Repositories),
            (Method::POST, "/api/v1/repositories", Area::Repositories),
            (Method::GET, "/api/v1/linear/issues", Area::Integrations),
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
    fn a_route_no_entry_names_has_no_operation() {
        for path in [
            "/api/v1/somewhere-new",
            "/metrics",
            "/api/orchestration/shell",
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
                Operation::SourceControl(SourceControlProxy::GitHub),
            ),
            (
                Method::POST,
                "/api/v1/repositories/r1/pull-requests",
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
            (
                Method::POST,
                "/api/v1/adapters/send",
                Operation::DirectMessage,
            ),
            (Method::POST, "/api/v1/auth/api-keys", Operation::Credential),
            (
                Method::GET,
                "/api/v1/workspaces/w1/credentials",
                Operation::Credential,
            ),
            (Method::GET, "/ws", Operation::Credential),
        ] {
            assert_eq!(op(method.clone(), path), Some(want), "{method} {path}");
        }
    }
}
