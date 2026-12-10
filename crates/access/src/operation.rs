//! The closed list of everything a task can attempt.

/// One thing a task attempts, as a gate sees it.
///
/// Every route, proxy prefix and sandbox gRPC call maps to exactly one of
/// these. A new kind of attempt is a new variant here and a row in
/// [`crate::decide`]'s tests, never a check inside a gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    /// Any request through a source-control proxy, and the REST routes that
    /// act on a pull request or a GitHub repository for the task.
    SourceControl(SourceControlProxy),
    /// A write a pull request or a push makes, beyond reaching its proxy.
    SourceControlWrite(SourceControlCapability),
    /// A model call through `/llm`.
    Model,
    /// Text sent through the backend to an outside model provider: `moat decide`.
    ThirdPartyModel,
    /// Reading a task: its row, messages, events, files, logs, status,
    /// Scripts, collections and Artifacts.
    ReadTask(Target),
    /// Changing or driving a task: a message, a reply, stop, cancel, close,
    /// file writes, Scripts, resize, restart, tags, TTL and visibility.
    DriveTask(Target),
    /// Creating a task, a child or a fork.
    CreateTask,
    /// Replying or reacting to a message through the Binding it came in on.
    AnswerMessage,
    /// Sending a person a new message outside any Binding.
    DirectMessage,
    /// A typed Linear route: reading, searching, commenting on, creating or
    /// updating an issue. Its team is a [`Place::LinearTeam`].
    Linear { write: bool },
    /// A new Slack post or thread outside any Binding, through
    /// `/adapters/send`. Its channel is a [`Place::SlackChannel`].
    Slack,
    /// Handing a Linear ticket to an agent: an app user as delegate or
    /// assignee, a label a Loop triggers on, an agent mention, or a parent or
    /// relation on a ticket a Loop's task is bound to.
    Handoff,
    /// Reading or writing memory at `scope`.
    Memory { scope: MemoryScope, write: bool },
    /// Reading or writing a record no task owns.
    Deployment { area: Area, write: bool },
    /// Reading a stored secret of `scope` for the task: `moat secret run`'s
    /// task secrets, or the user and team secrets its Sandbox's env carries.
    Secret(SecretScope),
    /// Minting or reading a credential, a session or an identity: API keys,
    /// tokens, passwords, provider credentials and UI-RPC tickets.
    Credential,
    /// Reading, setting or removing the provider token a bot user acts with,
    /// which the `credentials` lever's `botProviderTokens` grants.
    BotCredential,
}

/// Where an operation lands, once its handler has resolved it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place<'a> {
    /// A Linear team, by key.
    LinearTeam(&'a str),
    /// A Slack channel, by name; `shared` for a Slack Connect channel.
    SlackChannel { name: &'a str, shared: bool },
    /// A pull request, or a GitHub issue, a read or write lands on; `own`
    /// when an active Binding joins it to the caller's task, as opening it
    /// through `moat pr create` does.
    PullRequest { own: bool },
    /// A branch a fetch wants: `default` is the one the host's `HEAD` names,
    /// `own` one whose tip is a commit the caller's task pushed.
    Branch { default: bool, own: bool },
    /// The repository a git request names; `registered` when it is a
    /// Moatless repository row.
    Repository { registered: bool },
    /// Another task an operation names, by the class its stored access has.
    Task(TaskClass<'a>),
}

/// The isolation class of a task an operation names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskClass<'a> {
    Trusted,
    /// Sealed on the profile it names.
    Sealed(&'a str),
    /// Its access could not be read, or names no profile.
    Unknown,
}

/// Which task an operation on a task names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// A task the caller's Sandbox runs.
    Own,
    /// Any other task.
    Other,
}

/// The source-control proxy a request goes through, by the name a Sandbox
/// profile's `sourceControl` lists it with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
pub enum SourceControlProxy {
    /// `/git`: clone, fetch and push.
    #[serde(rename = "git")]
    Git,
    /// `/github`, the raw GitHub API passthrough, and GitHub's events route.
    #[serde(rename = "github")]
    GitHub,
    /// `/forgejo/{host}`, the raw Forgejo API passthrough.
    #[serde(rename = "forgejo")]
    Forgejo,
    /// The typed pull request routes: `/api/v1/repositories/{id}/pull-requests`
    /// and GitHub's under `/api/v1/github/repos`.
    #[serde(rename = "pullRequests")]
    PullRequests,
}

impl SourceControlProxy {
    pub const ALL: [SourceControlProxy; 4] =
        [Self::Git, Self::GitHub, Self::Forgejo, Self::PullRequests];

    /// The name a Sandbox profile's `sourceControl` lists it by.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::GitHub => "github",
            Self::Forgejo => "forgejo",
            Self::PullRequests => "pullRequests",
        }
    }
}

/// A write through a source-control proxy, by the word
/// `sourceControl.capabilities` lists it with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceControlCapability {
    /// Pushing a branch that is not the default one.
    Push,
    /// Opening, editing or commenting on a pull request, and commenting on an
    /// issue through GitHub's `issues/{number}/comments`.
    PullRequests,
    Approve,
    Merge,
    PushTags,
    PushDefaultBranch,
}

impl SourceControlCapability {
    /// The word `sourceControl.capabilities` lists it by.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::PullRequests => "pullRequests",
            Self::Approve => "approve",
            Self::Merge => "merge",
            Self::PushTags => "pushTags",
            Self::PushDefaultBranch => "pushDefaultBranch",
        }
    }

    /// The proxy the write goes through.
    pub fn proxy(self) -> SourceControlProxy {
        match self {
            Self::PullRequests | Self::Approve | Self::Merge => SourceControlProxy::PullRequests,
            Self::Push | Self::PushTags | Self::PushDefaultBranch => SourceControlProxy::Git,
        }
    }

    /// Whether it lands work without a person: a Sealed task never may.
    pub fn lands(self) -> bool {
        !matches!(self, Self::Push | Self::PullRequests)
    }
}

/// Whose stored secrets a task reads, in the precedence a key resolves by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SecretScope {
    /// Saved for this one task, as `moat secret request` does.
    Task,
    /// The task's run-as user's.
    User,
    /// The deployment's shared secrets, stored at `global` scope.
    Team,
}

impl SecretScope {
    /// Every scope, in precedence order.
    pub const ALL: [SecretScope; 3] = [SecretScope::Task, SecretScope::User, SecretScope::Team];

    /// The name the `secrets` lever lists it by.
    pub fn as_str(self) -> &'static str {
        match self {
            SecretScope::Task => "task",
            SecretScope::User => "user",
            SecretScope::Team => "team",
        }
    }
}

/// A memory scope, narrowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemoryScope {
    Task,
    Loop,
    Workspace,
    Repository,
    User,
    Global,
}

/// The records no task owns. There is no catch-all: a route that names none
/// of these has no entry, and a route without an entry is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    Users,
    Loops,
    Workspaces,
    Repositories,
    Secrets,
    Feedback,
    Plugins,
    Adapters,
    /// Linear and other provider APIs the backend calls for a task.
    Integrations,
    Tags,
    Agents,
    Uploads,
    /// Artifact records, reached by Artifact rather than by task.
    Artifacts,
    /// The deployment's event stream.
    Events,
    /// The caller's own identity and the deployment's version and settings.
    Account,
    /// Administration: users, settings, app credentials.
    Admin,
}
