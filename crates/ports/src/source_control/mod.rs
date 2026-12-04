//! A source control driver: one provider kind at one host, split into facets
//! named after T3 Code's `SourceControlDriver`.
//!
//! The driver crates (`crates/source-control-*`) implement the facets, and
//! `moatless-source-control` hands out one cached instance per kind and host.

mod driver;
mod events;
mod facets;
mod policy;
mod reviews;

pub use driver::{DriverFactory, SourceControlDriver};
pub use events::{
    CiRun, ConversationComment, HookTarget, InlineComment, InstalledHook, PullRequestEvent,
    PullRequestEventKind, PullRequestEvents, RepositoryEvent, Review, ReviewState,
    VerifiedDelivery, WebhookRejection, WebhookRequest,
};
#[cfg(feature = "test-support")]
pub use facets::MockProviderCredentials;
pub use facets::{
    BranchList, DirectoryEntry, DirectoryEntryKind, NewInlineComment, NewPullRequest,
    OrganizationListing, OrganizationRepository, PostedComment, PostedInlineComment,
    ProviderCredentials, PullRequest, PullRequestEdit, PullRequestState, PullRequests,
    ReactionTarget, SourceControl, SourceControlError, WatchFingerprint,
};
pub use policy::{
    GraphqlOperations, PolicyScope, PullRequestApiWrite, Refusal, SourceControlPolicy, repo_key,
};
pub use reviews::PullRequestReviews;
