//! The one decision every gate asks for.

use crate::access::TaskAccess;
use crate::lever::Names;
use crate::operation::{MemoryScope, Operation, Place, SecretScope, Target};

/// The `tracing` target every gate writes its decision-log line to: one line
/// per decision, with the gate, sandbox, task, access, operation and verdict.
pub const DECISION_LOG: &str = "moatless::decision";

/// The lever a refusal names, as the levers page calls it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lever {
    SourceControlProxies,
    ServiceProxies,
    ThirdPartyModels,
    TaskReads,
    TaskWrites,
    Delegate,
    DirectMessages,
    Memory,
    /// Whose stored secrets a task reads: the `secrets` lever.
    Secrets,
    /// The Linear teams a task reaches: the `linear` lever.
    Linear,
    /// The Slack channels a task posts new messages to: the `slack` lever.
    Slack,
    /// Records no task owns: users, Loops, feedback, secrets and the rest.
    Records,
    Credentials,
}

/// Proof that [`decide`] allowed an operation. Only `decide` builds one.
#[derive(Debug)]
pub struct Permit {
    operation: Operation,
}

impl Permit {
    pub fn operation(&self) -> Operation {
        self.operation
    }
}

/// Why [`decide`] refused an operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub lever: Lever,
    pub reason: &'static str,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.lever, self.reason)
    }
}

/// Whether `access` may attempt `operation`.
pub fn decide(access: &TaskAccess, operation: Operation) -> Result<Permit, Refusal> {
    let refused = |lever, reason| Err(Refusal { lever, reason });
    if operation == Operation::Credential {
        return refused(
            Lever::Credentials,
            "a sandbox never reaches a credential, a session or an identity",
        );
    }
    if let Operation::Secret(scope) = operation {
        if !access.secret_scopes().contains(&scope) {
            return refused(
                Lever::Secrets,
                "the task's policies leave out this secret scope",
            );
        }
        if access.sealed.is_some() && scope != SecretScope::Task {
            return refused(Lever::Secrets, "a sealed zone gets no user or team secret");
        }
        return Ok(Permit { operation });
    }
    let empty = |names: Names| matches!(names, Names::Only(n) if n.is_empty());
    match operation {
        Operation::Linear { .. } if empty(access.linear_teams()) => {
            return refused(Lever::Linear, "the task's policies list no Linear team");
        }
        Operation::Slack if empty(access.slack_channels()) => {
            return refused(Lever::Slack, "the task's policies list no Slack channel");
        }
        _ => {}
    }
    let Some(sealed) = access.sealed else {
        return Ok(Permit { operation });
    };
    match operation {
        Operation::SourceControl(_) => refused(
            Lever::SourceControlProxies,
            "the sealed profile lists no source-control proxy",
        ),
        Operation::ServiceProxy if !sealed.service_proxy => refused(
            Lever::ServiceProxies,
            "the sealed profile's zone relays no service",
        ),
        Operation::ThirdPartyModel => refused(
            Lever::ThirdPartyModels,
            "a sealed task sends no text to an outside model provider",
        ),
        Operation::ReadTask(Target::Other) => {
            refused(Lever::TaskReads, "a sealed task reads only its own task")
        }
        Operation::DriveTask(Target::Other) => {
            refused(Lever::TaskWrites, "a sealed task drives only its own task")
        }
        Operation::CreateTask => refused(Lever::Delegate, "a sealed task creates no task"),
        Operation::Handoff => refused(
            Lever::Delegate,
            "a sealed task hands no ticket to an agent: a person delegates it",
        ),
        Operation::DirectMessage => refused(
            Lever::DirectMessages,
            "a sealed task starts no conversation with a person",
        ),
        Operation::Memory { scope, .. } if scope > MemoryScope::Loop => refused(
            Lever::Memory,
            "a sealed task reaches only its own task's and Loop's memory",
        ),
        Operation::Deployment { .. } => refused(
            Lever::Records,
            "a sealed task reaches no record outside its own task",
        ),
        _ => Ok(Permit { operation }),
    }
}

/// [`decide`], then whether `place`, which the handler resolved, is one the
/// task's levers reach. A Linear team key matches in any case.
pub fn decide_at(
    access: &TaskAccess,
    operation: Operation,
    place: Place<'_>,
) -> Result<Permit, Refusal> {
    let permit = decide(access, operation)?;
    let refused = |lever, reason| Err(Refusal { lever, reason });
    let lists = |names: Names, name: &str| match names {
        Names::Any => true,
        Names::Only(names) => names.iter().any(|n| n.eq_ignore_ascii_case(name)),
    };
    match place {
        Place::LinearTeam(team) if !lists(access.linear_teams(), team) => refused(
            Lever::Linear,
            "the task's policies leave out this Linear team",
        ),
        Place::SlackChannel { shared: true, .. } if access.sealed.is_some() => refused(
            Lever::Slack,
            "a sealed task posts to no Slack Connect channel, listed or not",
        ),
        Place::SlackChannel { name, .. }
            if !lists(access.slack_channels(), name.trim_start_matches('#')) =>
        {
            refused(
                Lever::Slack,
                "the task's policies leave out this Slack channel",
            )
        }
        _ => Ok(permit),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::Profile;
    use crate::lever::{LeverKey, Value};
    use crate::operation::{Area, SourceControlProxy};

    fn sealed(services: bool) -> TaskAccess {
        TaskAccess::of_profile(Some(Profile {
            name: "prod-observability",
            sealed: true,
            services,
        }))
    }

    fn open_profile() -> TaskAccess {
        TaskAccess::of_profile(Some(Profile {
            name: "nonprod",
            sealed: false,
            services: true,
        }))
    }

    /// Every variant, so a new one without a row fails to compile here.
    fn every_operation() -> Vec<Operation> {
        use Operation as O;
        let mut all = vec![
            O::ServiceProxy,
            O::Model,
            O::ThirdPartyModel,
            O::ReadTask(Target::Own),
            O::ReadTask(Target::Other),
            O::DriveTask(Target::Own),
            O::DriveTask(Target::Other),
            O::CreateTask,
            O::AnswerMessage,
            O::DirectMessage,
            O::Linear { write: false },
            O::Linear { write: true },
            O::Slack,
            O::Handoff,
            O::Credential,
        ];
        for proxy in [
            SourceControlProxy::Git,
            SourceControlProxy::GitHub,
            SourceControlProxy::Forgejo,
            SourceControlProxy::PullRequests,
        ] {
            all.push(O::SourceControl(proxy));
        }
        for scope in SecretScope::ALL {
            all.push(O::Secret(scope));
        }
        for scope in [
            MemoryScope::Task,
            MemoryScope::Loop,
            MemoryScope::Workspace,
            MemoryScope::Repository,
            MemoryScope::User,
            MemoryScope::Global,
        ] {
            all.push(O::Memory {
                scope,
                write: false,
            });
            all.push(O::Memory { scope, write: true });
        }
        for area in [
            Area::Users,
            Area::Loops,
            Area::Workspaces,
            Area::Repositories,
            Area::Secrets,
            Area::Feedback,
            Area::Plugins,
            Area::Adapters,
            Area::Integrations,
            Area::Tags,
            Area::Agents,
            Area::Uploads,
            Area::Artifacts,
            Area::Events,
            Area::Account,
            Area::Admin,
        ] {
            all.push(O::Deployment { area, write: false });
            all.push(O::Deployment { area, write: true });
        }
        all.iter().for_each(|o| match o {
            O::SourceControl(_)
            | O::ServiceProxy
            | O::Model
            | O::ThirdPartyModel
            | O::ReadTask(_)
            | O::DriveTask(_)
            | O::CreateTask
            | O::AnswerMessage
            | O::DirectMessage
            | O::Linear { .. }
            | O::Slack
            | O::Handoff
            | O::Memory { .. }
            | O::Secret(_)
            | O::Deployment { .. }
            | O::Credential => {}
        });
        all
    }

    /// The sealed lockdown: what a sealed task may still do.
    fn sealed_allows(operation: Operation, services: bool) -> Option<Lever> {
        use Operation as O;
        match operation {
            O::SourceControl(_) => Some(Lever::SourceControlProxies),
            O::ServiceProxy if !services => Some(Lever::ServiceProxies),
            O::ThirdPartyModel => Some(Lever::ThirdPartyModels),
            O::ReadTask(Target::Other) => Some(Lever::TaskReads),
            O::DriveTask(Target::Other) => Some(Lever::TaskWrites),
            O::CreateTask => Some(Lever::Delegate),
            O::DirectMessage => Some(Lever::DirectMessages),
            O::Linear { .. } => Some(Lever::Linear),
            O::Slack => Some(Lever::Slack),
            O::Handoff => Some(Lever::Delegate),
            O::Memory {
                scope:
                    MemoryScope::Workspace
                    | MemoryScope::Repository
                    | MemoryScope::User
                    | MemoryScope::Global,
                ..
            } => Some(Lever::Memory),
            O::Deployment { .. } => Some(Lever::Records),
            O::Credential => Some(Lever::Credentials),
            O::Secret(SecretScope::User | SecretScope::Team) => Some(Lever::Secrets),
            O::Secret(SecretScope::Task)
            | O::ServiceProxy
            | O::Model
            | O::ReadTask(Target::Own)
            | O::DriveTask(Target::Own)
            | O::AnswerMessage
            | O::Memory { .. } => None,
        }
    }

    #[test]
    fn a_sealed_task_reaches_only_itself_its_model_and_its_listed_services() {
        for services in [false, true] {
            let access = sealed(services);
            for operation in every_operation() {
                let got = decide(&access, operation).err().map(|r| r.lever);
                assert_eq!(
                    got,
                    sealed_allows(operation, services),
                    "{operation:?} with services={services}"
                );
            }
        }
    }

    #[test]
    fn an_open_task_is_refused_only_a_credential() {
        for access in [
            TaskAccess::open(),
            open_profile(),
            TaskAccess::of_profile(None),
        ] {
            for operation in every_operation() {
                let got = decide(&access, operation).err().map(|r| r.lever);
                let want = (operation == Operation::Credential).then_some(Lever::Credentials);
                assert_eq!(got, want, "{operation:?} as {}", access.name());
            }
        }
    }

    #[test]
    fn a_secret_scope_the_policies_leave_out_is_refused_whatever_the_profile() {
        for mut access in [open_profile(), sealed(true)] {
            let only_task = Value::parse(LeverKey::Secrets, &serde_json::json!(["task"]));
            access
                .levers
                .set(LeverKey::Secrets, only_task.expect("parses"));
            let refused = |scope| {
                decide(&access, Operation::Secret(scope))
                    .err()
                    .map(|r| r.lever)
            };
            assert_eq!(refused(SecretScope::Task), None);
            assert_eq!(refused(SecretScope::User), Some(Lever::Secrets));
            assert_eq!(refused(SecretScope::Team), Some(Lever::Secrets));
            assert_eq!(access.secret_scopes(), vec![SecretScope::Task]);
        }
        let mut none = open_profile();
        none.levers
            .set(LeverKey::Secrets, Value::narrowest(LeverKey::Secrets));
        assert!(none.secret_scopes().is_empty());
        assert_eq!(
            TaskAccess::open().secret_scopes(),
            SecretScope::ALL.to_vec()
        );
    }

    fn with(mut access: TaskAccess, key: LeverKey, raw: serde_json::Value) -> TaskAccess {
        access
            .levers
            .set(key, Value::parse(key, &raw).expect("parses"));
        access
    }

    #[test]
    fn a_sealed_task_reaches_only_the_teams_and_channels_a_policy_lists() {
        let access = with(sealed(true), LeverKey::Linear, serde_json::json!(["OP"]));
        let access = with(access, LeverKey::Slack, serde_json::json!(["alerts-major"]));
        let at = |operation, place| decide_at(&access, operation, place).err().map(|r| r.lever);
        let comment = Operation::Linear { write: true };
        assert_eq!(at(comment, Place::LinearTeam("op")), None);
        assert_eq!(at(comment, Place::LinearTeam("SP")), Some(Lever::Linear));
        let channel = |name, shared| Place::SlackChannel { name, shared };
        assert_eq!(at(Operation::Slack, channel("#alerts-major", false)), None);
        assert_eq!(
            at(Operation::Slack, channel("general", false)),
            Some(Lever::Slack)
        );
        assert_eq!(
            at(Operation::Slack, channel("alerts-major", true)),
            Some(Lever::Slack),
            "Slack Connect is refused even when listed"
        );
        assert_eq!(
            decide(&access, Operation::Handoff).err().map(|r| r.lever),
            Some(Lever::Delegate)
        );
        assert_eq!(
            decide(&access, Operation::DirectMessage)
                .err()
                .map(|r| r.lever),
            Some(Lever::DirectMessages)
        );
    }

    #[test]
    fn a_trusted_task_reaches_every_team_until_a_policy_narrows_it() {
        let open = open_profile();
        assert!(
            decide_at(
                &open,
                Operation::Slack,
                Place::SlackChannel {
                    name: "anything",
                    shared: true,
                }
            )
            .is_ok()
        );
        let narrowed = with(open, LeverKey::Linear, serde_json::json!(["OP"]));
        let team = |key| {
            decide_at(
                &narrowed,
                Operation::Linear { write: false },
                Place::LinearTeam(key),
            )
        };
        assert!(team("OP").is_ok());
        assert_eq!(team("SP").err().map(|r| r.lever), Some(Lever::Linear));
        let none = with(open_profile(), LeverKey::Linear, serde_json::json!([]));
        assert_eq!(
            decide(&none, Operation::Linear { write: false })
                .err()
                .map(|r| r.lever),
            Some(Lever::Linear)
        );
        assert!(decide(&narrowed, Operation::Handoff).is_ok());
    }

    #[test]
    fn the_model_gateway_stays_open_to_a_sealed_task() {
        let permit = decide(&sealed(false), Operation::Model);
        assert_eq!(permit.map(|p| p.operation()), Ok(Operation::Model));
    }

    #[test]
    fn the_access_is_named_for_the_decision_log() {
        assert_eq!(sealed(false).name(), "sealed");
        assert_eq!(open_profile().name(), "open");
        assert!(!open_profile().is_sealed());
    }
}
