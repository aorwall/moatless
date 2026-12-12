//! The one decision every gate asks for.

use crate::access::TaskAccess;
use crate::lever::Names;
use crate::operation::{
    Area, MemoryScope, Operation, Place, SecretScope, SourceControlProxy, TaskClass,
};

/// The `tracing` target every gate writes its decision-log line to: one line
/// per decision, with the gate, sandbox, task, access, operation and verdict.
pub const DECISION_LOG: &str = "moatless::decision";

/// The lever a refusal names, as the levers page calls it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lever {
    SourceControlProxies,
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
    /// Whose adapter messages reach a Sealed task unwrapped: the
    /// `trustedSenders` lever.
    TrustedSenders,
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
    if operation == Operation::BotCredential {
        if access.sealed.is_some() {
            return refused(Lever::Credentials, "a sealed task writes no credential");
        }
        if !access.writes_bot_provider_tokens() {
            return refused(
                Lever::Credentials,
                "the task's policies leave out `credentials: [botProviderTokens]`",
            );
        }
        return Ok(Permit { operation });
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
        return trusted(access, operation);
    };
    match operation {
        Operation::SourceControl(SourceControlProxy::GitHub | SourceControlProxy::Forgejo) => {
            refused(
                Lever::SourceControlProxies,
                "a sealed task calls no raw provider API: its answers cannot be wrapped",
            )
        }
        Operation::SourceControl(proxy) if !sealed.lists(proxy) => refused(
            Lever::SourceControlProxies,
            "the sealed profile does not list this source-control proxy",
        ),
        Operation::SourceControlWrite(capability) if !sealed.lists(capability.proxy()) => refused(
            Lever::SourceControlProxies,
            "the sealed profile does not list the proxy this write goes through",
        ),
        Operation::SourceControlWrite(capability) if capability.lands() => refused(
            Lever::SourceControlProxies,
            "a person approves, merges, tags and pushes the default branch for a sealed task",
        ),
        Operation::SourceControlWrite(capability) if !access.has_capability(capability) => refused(
            Lever::SourceControlProxies,
            "the task's policies leave out this sourceControl capability",
        ),
        Operation::ThirdPartyModel => refused(
            Lever::ThirdPartyModels,
            "a sealed task sends no text to an outside model provider",
        ),
        // No `ReadTask(Other)` or `DriveTask(Other)` arm: a route cannot tell
        // the target's class. The data gate decides a read, and the caller
        // passes a drive's target to `decide_at` as `Place::Task`.
        // `CreateTask` is allowed: `Source::parent` pins a Sealed parent's
        // child to the parent's own profile, and creation refuses any other.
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
        // Repositories it clones anyway, and the user directory it names an
        // assignee from: both lists flow into the zone, as a Trusted task's
        // answers do, and carry no credential. A write changes what others read.
        Operation::Deployment {
            area: Area::Repositories | Area::Users,
            write: false,
        } => Ok(Permit { operation }),
        Operation::Deployment { .. } => refused(
            Lever::Records,
            "a sealed task reaches no record outside its own task",
        ),
        _ => Ok(Permit { operation }),
    }
}

/// [`decide`] for a Trusted task: every operation but a source-control one
/// its profile's `sourceControl` or its policies' capabilities leave out.
fn trusted(access: &TaskAccess, operation: Operation) -> Result<Permit, Refusal> {
    let refused = |reason| {
        Err(Refusal {
            lever: Lever::SourceControlProxies,
            reason,
        })
    };
    match operation {
        Operation::SourceControl(proxy) if !access.reaches(proxy) => {
            refused("the task's profile does not list this source-control proxy")
        }
        Operation::SourceControlWrite(capability) if !access.reaches(capability.proxy()) => {
            refused("the task's profile does not list the proxy this write goes through")
        }
        Operation::SourceControlWrite(capability) if !access.has_capability(capability) => {
            refused("the task's policies leave out this sourceControl capability")
        }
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
        Place::PullRequest { own: false } if access.sealed.is_some() => refused(
            Lever::SourceControlProxies,
            "a sealed task reads and writes only a pull request bound to it",
        ),
        Place::Branch {
            default: false,
            own: false,
        } if access.sealed.is_some() => refused(
            Lever::SourceControlProxies,
            "a sealed task fetches only the default branch and the branches it pushed",
        ),
        Place::Repository { registered: false } if access.sealed.is_some() => refused(
            Lever::SourceControlProxies,
            "a sealed task reaches only registered repositories",
        ),
        Place::Task(class) if access.sealed.is_some() => {
            let same = matches!((class, access.sealed_profile()),
                (TaskClass::Sealed(target), Some(own)) if !own.is_empty() && target == own);
            if same {
                Ok(permit)
            } else {
                refused(
                    Lever::TaskWrites,
                    "a sealed task drives only its own task and tasks sealed on its profile",
                )
            }
        }
        _ => Ok(permit),
    }
}

/// Where a new Task sits in its tree, counted over `created_by` edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lineage {
    /// Its ancestors: 1 for a child of a root Task.
    pub depth: u64,
    /// The open children its parent has already.
    pub siblings: u64,
}

/// Whether a Task whose compiled access is `access` may be created at `lineage`.
///
/// Reads its `delegate.depth` and `delegate.children` levers. A lever with no
/// limit ignores its count, so a caller need not compute it.
pub fn decide_delegation(access: &TaskAccess, lineage: Lineage) -> Result<(), Refusal> {
    let limits = access.delegate_limits();
    if limits.depth.is_some_and(|max| lineage.depth > max) {
        return Err(Refusal {
            lever: Lever::Delegate,
            reason: "the task would sit deeper than `delegate.depth` allows",
        });
    }
    if limits.children.is_some_and(|max| lineage.siblings >= max) {
        return Err(Refusal {
            lever: Lever::Delegate,
            reason: "its parent already has the children `delegate.children` allows",
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::Profile;
    use crate::lever::{LeverKey, Value};
    use crate::operation::{SourceControlCapability, Target};

    fn sealed() -> TaskAccess {
        TaskAccess::of_profile(Some(Profile {
            name: "prod-observability",
            sealed: true,
            source_control: Some(&[]),
        }))
    }

    /// Every capability, in the order the lever lists them.
    const CAPABILITIES: [SourceControlCapability; 6] = [
        SourceControlCapability::Push,
        SourceControlCapability::PullRequests,
        SourceControlCapability::Approve,
        SourceControlCapability::Merge,
        SourceControlCapability::PushTags,
        SourceControlCapability::PushDefaultBranch,
    ];

    fn open_profile() -> TaskAccess {
        TaskAccess::of_profile(Some(Profile {
            name: "nonprod",
            sealed: false,
            source_control: None,
        }))
    }

    /// Every variant, so a new one without a row fails to compile here.
    fn every_operation() -> Vec<Operation> {
        use Operation as O;
        let mut all = vec![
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
            O::BotCredential,
        ];
        for proxy in [
            SourceControlProxy::Git,
            SourceControlProxy::GitHub,
            SourceControlProxy::Forgejo,
            SourceControlProxy::PullRequests,
        ] {
            all.push(O::SourceControl(proxy));
        }
        for capability in CAPABILITIES {
            all.push(O::SourceControlWrite(capability));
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
            | O::SourceControlWrite(_)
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
            | O::Credential
            | O::BotCredential => {}
        });
        all
    }

    /// The sealed lockdown: what a sealed task may still do.
    fn sealed_allows(operation: Operation) -> Option<Lever> {
        use Operation as O;
        match operation {
            O::SourceControl(_) | O::SourceControlWrite(_) => Some(Lever::SourceControlProxies),
            O::ThirdPartyModel => Some(Lever::ThirdPartyModels),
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
            O::Deployment {
                area: Area::Repositories | Area::Users,
                write: false,
            } => None,
            O::Deployment { .. } => Some(Lever::Records),
            O::Credential | O::BotCredential => Some(Lever::Credentials),
            O::Secret(SecretScope::User | SecretScope::Team) => Some(Lever::Secrets),
            O::Secret(SecretScope::Task)
            | O::Model
            | O::ReadTask(_)
            | O::DriveTask(_)
            | O::CreateTask
            | O::AnswerMessage
            | O::Memory { .. } => None,
        }
    }

    #[test]
    fn a_sealed_task_reaches_only_itself_its_model_and_the_repositories() {
        let access = sealed();
        for operation in every_operation() {
            let got = decide(&access, operation).err().map(|r| r.lever);
            assert_eq!(got, sealed_allows(operation), "{operation:?}");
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
                let want = matches!(operation, Operation::Credential | Operation::BotCredential)
                    .then_some(Lever::Credentials);
                assert_eq!(got, want, "{operation:?} as {}", access.name());
            }
        }
    }

    #[test]
    fn only_a_policy_listing_bot_provider_tokens_reaches_a_bot_credential() {
        let grant = Value::parse(
            LeverKey::Credentials,
            &serde_json::json!(["botProviderTokens"]),
        )
        .expect("parses");
        let refused = |access: &TaskAccess| {
            decide(access, Operation::BotCredential)
                .err()
                .map(|r| r.lever)
        };

        let mut granted = open_profile();
        granted.from_policy = true;
        granted.levers.set(LeverKey::Credentials, grant.clone());
        assert_eq!(refused(&granted), None);

        let mut unlisted = open_profile();
        unlisted.from_policy = true;
        unlisted.levers.set(
            LeverKey::Credentials,
            Value::narrowest(LeverKey::Credentials),
        );
        assert_eq!(refused(&unlisted), Some(Lever::Credentials));

        // Widest because no policy compiled it, not because one granted it.
        assert_eq!(refused(&TaskAccess::open()), Some(Lever::Credentials));

        let mut sealed = sealed();
        sealed.from_policy = true;
        sealed.levers.set(LeverKey::Credentials, grant);
        assert_eq!(refused(&sealed), Some(Lever::Credentials));
        assert_eq!(
            decide(&granted, Operation::Credential)
                .err()
                .map(|r| r.lever),
            Some(Lever::Credentials),
            "the grant opens no other credential"
        );
    }

    #[test]
    fn a_secret_scope_the_policies_leave_out_is_refused_whatever_the_profile() {
        for mut access in [open_profile(), sealed()] {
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

    #[test]
    fn a_sealed_task_pushes_and_opens_pull_requests_only_through_listed_proxies() {
        let listed = |source_control| {
            TaskAccess::of_profile(Some(Profile {
                name: "prod-observability",
                sealed: true,
                source_control: Some(source_control),
            }))
        };
        let refused =
            |access: &TaskAccess, operation| decide(access, operation).err().map(|r| r.lever);
        let git = Operation::SourceControl(SourceControlProxy::Git);
        let pulls = Operation::SourceControl(SourceControlProxy::PullRequests);
        let raw = Operation::SourceControl(SourceControlProxy::GitHub);
        let both = listed(&[
            SourceControlProxy::Git,
            SourceControlProxy::PullRequests,
            SourceControlProxy::GitHub,
        ]);
        assert_eq!(refused(&both, git), None);
        assert_eq!(refused(&both, pulls), None);
        assert_eq!(
            refused(&both, raw),
            Some(Lever::SourceControlProxies),
            "a raw provider API is refused even when listed"
        );
        let only_git = listed(&[SourceControlProxy::Git]);
        assert_eq!(refused(&only_git, pulls), Some(Lever::SourceControlProxies));

        let pushes = with(
            both,
            LeverKey::Capabilities,
            serde_json::json!([
                "push",
                "pullRequests",
                "merge",
                "approve",
                "pushTags",
                "pushDefaultBranch"
            ]),
        );
        for capability in CAPABILITIES {
            let got = refused(&pushes, Operation::SourceControlWrite(capability));
            let want = capability.lands().then_some(Lever::SourceControlProxies);
            assert_eq!(
                got, want,
                "{capability:?}: a person lands a sealed task's work"
            );
        }
        assert_eq!(
            refused(
                &only_git,
                Operation::SourceControlWrite(SourceControlCapability::PullRequests)
            ),
            Some(Lever::SourceControlProxies),
            "a pull request write needs the pullRequests proxy"
        );
        let comment = Operation::SourceControlWrite(SourceControlCapability::PullRequests);
        let on = |access: &TaskAccess, own| {
            decide_at(access, comment, Place::PullRequest { own })
                .err()
                .map(|r| r.lever)
        };
        assert_eq!(on(&pushes, true), None);
        assert_eq!(
            on(&pushes, false),
            Some(Lever::SourceControlProxies),
            "a sealed task writes only to its own pull request"
        );
        assert_eq!(
            on(&open_profile(), false),
            None,
            "a trusted task writes to any"
        );
        let closed = with(
            listed(&[SourceControlProxy::Git]),
            LeverKey::Capabilities,
            serde_json::json!([]),
        );
        assert_eq!(
            refused(
                &closed,
                Operation::SourceControlWrite(SourceControlCapability::Push)
            ),
            Some(Lever::SourceControlProxies),
            "a policy that leaves out sourceControl lets a sealed task push nothing"
        );
    }

    #[test]
    fn a_sealed_task_drives_only_tasks_sealed_on_its_profile() {
        let drive = Operation::DriveTask(Target::Other);
        let on = |access: &TaskAccess, class| {
            decide_at(access, drive, Place::Task(class))
                .err()
                .map(|r| r.lever)
        };
        let sealed = sealed();
        assert_eq!(on(&sealed, TaskClass::Sealed("prod-observability")), None);
        for class in [
            TaskClass::Trusted,
            TaskClass::Sealed("sealed-test"),
            TaskClass::Unknown,
        ] {
            assert_eq!(on(&sealed, class), Some(Lever::TaskWrites), "{class:?}");
        }
        assert_eq!(
            on(&open_profile(), TaskClass::Sealed("prod-observability")),
            None,
            "a trusted task's drive is the write rules' to decide"
        );
    }

    #[test]
    fn a_sealed_task_fetches_only_registered_repositories_their_default_branch_and_its_own() {
        let access = TaskAccess::of_profile(Some(Profile {
            name: "prod-observability",
            sealed: true,
            source_control: Some(&[SourceControlProxy::Git, SourceControlProxy::PullRequests]),
        }));
        let fetch = Operation::SourceControl(SourceControlProxy::Git);
        let at =
            |access: &TaskAccess, place| decide_at(access, fetch, place).err().map(|r| r.lever);
        let branch = |default, own| Place::Branch { default, own };
        assert_eq!(at(&access, branch(true, false)), None, "the default branch");
        assert_eq!(at(&access, branch(false, true)), None, "its own branch");
        assert_eq!(
            at(&access, branch(false, false)),
            Some(Lever::SourceControlProxies),
            "somebody else's branch"
        );
        assert_eq!(at(&access, Place::Repository { registered: true }), None);
        assert_eq!(
            at(&access, Place::Repository { registered: false }),
            Some(Lever::SourceControlProxies)
        );
        assert_eq!(at(&open_profile(), branch(false, false)), None);
        assert_eq!(
            at(&open_profile(), Place::Repository { registered: false }),
            None
        );
    }

    #[test]
    fn a_sealed_task_reads_only_its_own_pull_requests() {
        let access = TaskAccess::of_profile(Some(Profile {
            name: "prod-observability",
            sealed: true,
            source_control: Some(&[SourceControlProxy::PullRequests]),
        }));
        let read = Operation::SourceControl(SourceControlProxy::PullRequests);
        let at = |access: &TaskAccess, own| {
            decide_at(access, read, Place::PullRequest { own })
                .err()
                .map(|r| r.lever)
        };
        assert_eq!(at(&access, true), None);
        assert_eq!(at(&access, false), Some(Lever::SourceControlProxies));
        assert_eq!(at(&open_profile(), false), None);
    }

    #[test]
    fn a_sealed_task_reads_the_repositories_and_the_users_and_writes_neither() {
        for area in [Area::Repositories, Area::Users] {
            let refused = |write| {
                decide(&sealed(), Operation::Deployment { area, write })
                    .err()
                    .map(|r| r.lever)
            };
            assert_eq!(refused(false), None, "{area:?}");
            assert_eq!(refused(true), Some(Lever::Records), "{area:?}");
        }
        let admin = Operation::Deployment {
            area: Area::Admin,
            write: false,
        };
        assert_eq!(
            decide(&sealed(), admin).err().map(|r| r.lever),
            Some(Lever::Records),
            "the admin user pages are not the directory"
        );
    }

    #[test]
    fn a_sealed_task_creates_a_task_but_hands_no_ticket_to_an_agent() {
        let access = sealed();
        assert!(decide(&access, Operation::CreateTask).is_ok());
        assert_eq!(
            decide(&access, Operation::Handoff).err().map(|r| r.lever),
            Some(Lever::Delegate)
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
        let access = with(sealed(), LeverKey::Linear, serde_json::json!(["OP"]));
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
    fn a_trusted_task_reaches_only_the_proxies_its_profile_lists() {
        let listed = |source_control| {
            TaskAccess::of_profile(Some(Profile {
                name: "open-internet",
                sealed: false,
                source_control,
            }))
        };
        let refused =
            |access: &TaskAccess, operation| decide(access, operation).err().map(|r| r.lever);
        let none = listed(Some(&[]));
        for proxy in SourceControlProxy::ALL {
            assert_eq!(
                refused(&none, Operation::SourceControl(proxy)),
                Some(Lever::SourceControlProxies),
                "{proxy:?}"
            );
        }
        for capability in CAPABILITIES {
            assert_eq!(
                refused(&none, Operation::SourceControlWrite(capability)),
                Some(Lever::SourceControlProxies),
                "{capability:?}"
            );
        }
        let git = listed(Some(&[SourceControlProxy::Git]));
        assert_eq!(
            refused(&git, Operation::SourceControl(SourceControlProxy::Git)),
            None
        );
        assert_eq!(
            refused(&git, Operation::SourceControl(SourceControlProxy::GitHub)),
            Some(Lever::SourceControlProxies),
            "a profile that lists proxies leaves out every raw provider API"
        );
    }

    #[test]
    fn a_trusted_task_writes_only_what_its_policies_capabilities_list() {
        let access = with(
            open_profile(),
            LeverKey::Capabilities,
            serde_json::json!(["pullRequests"]),
        );
        for capability in CAPABILITIES {
            let got = decide(&access, Operation::SourceControlWrite(capability))
                .err()
                .map(|r| r.lever);
            let want = (capability != SourceControlCapability::PullRequests)
                .then_some(Lever::SourceControlProxies);
            assert_eq!(got, want, "{capability:?}");
        }
        assert!(
            decide(&access, Operation::SourceControl(SourceControlProxy::Git)).is_ok(),
            "a capability bounds writes, not a clone"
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
    fn delegation_is_refused_past_its_depth_and_at_its_children() {
        let limited = with(
            with(sealed(), LeverKey::DelegateDepth, serde_json::json!(2)),
            LeverKey::DelegateChildren,
            serde_json::json!(3),
        );
        let at = |depth, siblings| {
            decide_delegation(&limited, Lineage { depth, siblings })
                .err()
                .map(|r| r.reason)
        };
        assert_eq!(at(2, 2), None, "the deepest and last allowed");
        assert_eq!(
            at(3, 0),
            Some("the task would sit deeper than `delegate.depth` allows")
        );
        assert_eq!(
            at(1, 3),
            Some("its parent already has the children `delegate.children` allows")
        );
        let open = Lineage {
            depth: u64::MAX,
            siblings: u64::MAX,
        };
        assert!(decide_delegation(&open_profile(), open).is_ok());
        let none = with(
            open_profile(),
            LeverKey::DelegateDepth,
            serde_json::json!(0),
        );
        assert!(
            decide_delegation(
                &none,
                Lineage {
                    depth: 1,
                    siblings: 0
                }
            )
            .is_err(),
            "depth 0 allows no child"
        );
    }

    #[test]
    fn the_model_gateway_stays_open_to_a_sealed_task() {
        let permit = decide(&sealed(), Operation::Model);
        assert_eq!(permit.map(|p| p.operation()), Ok(Operation::Model));
    }

    #[test]
    fn the_access_is_named_for_the_decision_log() {
        assert_eq!(sealed().name(), "sealed");
        assert_eq!(open_profile().name(), "open");
        assert!(!open_profile().is_sealed());
    }
}
