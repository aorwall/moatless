//! GitHub's `policy` facet: the REST and GraphQL writes a sandbox may send.
//!
//! A write must name a repository in the `PolicyScope` and fall in the
//! allowed set; approving and merging each need a grant capability.

mod graphql;
mod rest;
mod rules;

pub use rules::GithubPolicy;
