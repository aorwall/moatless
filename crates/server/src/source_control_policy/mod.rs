//! What a sandbox may write through the provider API and git proxies.
//!
//! Reads stay open to whatever the token reaches. A write must name a
//! repository the Workspace places or its grant's `githubPolicy.extraRepos`
//! lists, and pass its provider's `policy` facet; approving, merging, pushing
//! tags and pushing the default branch each need a grant capability. A GraphQL
//! node is resolved to its repository first. Under
//! `GITHUB_PROXY_POLICY_MODE=log` a refusal is logged and the request goes on.

mod policy;
pub(crate) mod push;
mod scope;
#[cfg(test)]
pub(crate) mod test_support;

pub(crate) use moatless_ports::source_control::{Refusal, repo_key};
pub(crate) use policy::Request;
pub use policy::WorkspacePolicy;
