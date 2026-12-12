//! Each lever of a Task access, with where its value came from.

use crate::access::TaskAccess;
use crate::decide::Lever;
use crate::operation::SourceControlProxy;

/// One lever's value in a Task access, and its source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explained {
    pub lever: Lever,
    pub value: &'static str,
    /// `profile <name>`, or `default` when no profile narrowed it.
    pub source: String,
}

/// Every lever `access` narrows, widest-first sources aside: one row per lever.
pub fn explain(access: &TaskAccess) -> Vec<Explained> {
    let source = access
        .profile
        .as_deref()
        .map_or_else(|| "default".to_string(), |name| format!("profile {name}"));
    let row = |lever, value| Explained {
        lever,
        value,
        source: source.clone(),
    };
    let Some(sealed) = access.sealed else {
        let reached = access.proxies.as_ref().map_or("all", |_| {
            listed(
                access.reaches(SourceControlProxy::Git),
                access.reaches(SourceControlProxy::PullRequests),
            )
        });
        return vec![
            row(Lever::SourceControlProxies, reached),
            row(Lever::ThirdPartyModels, "allowed"),
            row(Lever::TaskReads, "Trusted tasks the owner sees"),
            row(Lever::TaskWrites, "its own tasks and their descendants"),
            row(
                Lever::Delegate,
                "within `delegate.depth` and `delegate.children`",
            ),
            row(Lever::DirectMessages, "allowed"),
            row(Lever::Memory, "every scope"),
            row(Lever::Secrets, "the policies' scopes"),
            row(Lever::Linear, "the policies' teams, any when unset"),
            row(Lever::Slack, "the policies' channels, any when unset"),
            row(
                Lever::TrustedSenders,
                "the logins every policy lists; unset gives every linked writer",
            ),
            row(Lever::Records, "driver"),
            row(
                Lever::Credentials,
                if access.writes_bot_provider_tokens() {
                    "bot provider tokens"
                } else {
                    "none"
                },
            ),
        ];
    };
    vec![
        row(
            Lever::SourceControlProxies,
            listed(sealed.git, sealed.pull_requests),
        ),
        row(Lever::ThirdPartyModels, "none"),
        row(
            Lever::TaskReads,
            "tasks the owner sees, Trusted or Sealed on its profile",
        ),
        row(Lever::TaskWrites, "its own tasks"),
        row(
            Lever::Delegate,
            "children on its own profile; no ticket handed to an agent",
        ),
        row(Lever::DirectMessages, "none"),
        row(Lever::Memory, "task and Loop"),
        row(Lever::Secrets, "the policies' task scope"),
        row(
            Lever::Linear,
            "the teams every policy lists; unset or `any` alone gives none",
        ),
        row(
            Lever::Slack,
            "the channels every policy lists; unset or `any` alone gives none, no Slack Connect",
        ),
        row(
            Lever::TrustedSenders,
            "writers linked to a login every policy lists; unset gives none",
        ),
        row(Lever::Records, "reads the users and the repositories"),
        row(Lever::Credentials, "none"),
    ]
}

/// The proxies a profile's `sourceControl` lists, which never names a raw
/// provider API.
fn listed(git: bool, pull_requests: bool) -> &'static str {
    match (git, pull_requests) {
        (false, false) => "none",
        (true, false) => "git, as the profile lists",
        (false, true) => "pull requests, as the profile lists",
        (true, true) => "git and pull requests, as the profile lists",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::Profile;

    #[test]
    fn a_sealed_access_names_its_profile_on_every_lever() {
        let access = TaskAccess::of_profile(Some(Profile {
            name: "obs",
            sealed: true,
            source_control: Some(&[]),
        }));
        let rows = explain(&access);
        assert!(rows.iter().all(|r| r.source == "profile obs"));
        let proxies = rows
            .iter()
            .find(|r| r.lever == Lever::SourceControlProxies)
            .map(|r| r.value);
        assert_eq!(proxies, Some("none"));
    }

    #[test]
    fn a_sealed_access_delegates_on_its_profile_and_reads_the_users() {
        let access = TaskAccess::of_profile(Some(Profile {
            name: "obs",
            sealed: true,
            source_control: Some(&[]),
        }));
        let rows = explain(&access);
        let value = |lever| rows.iter().find(|r| r.lever == lever).map(|r| r.value);
        assert_eq!(
            value(Lever::Delegate),
            Some("children on its own profile; no ticket handed to an agent")
        );
        assert_eq!(
            value(Lever::Records),
            Some("reads the users and the repositories")
        );
    }

    #[test]
    fn a_trusted_access_names_the_proxies_its_profile_lists() {
        let proxies = |source_control| {
            let access = TaskAccess::of_profile(Some(Profile {
                name: "open-internet",
                sealed: false,
                source_control,
            }));
            explain(&access)
                .into_iter()
                .find(|r| r.lever == Lever::SourceControlProxies)
                .map(|r| r.value)
        };
        assert_eq!(proxies(None), Some("all"));
        assert_eq!(proxies(Some(&[])), Some("none"));
        assert_eq!(
            proxies(Some(&[SourceControlProxy::Git])),
            Some("git, as the profile lists")
        );
    }

    #[test]
    fn an_open_access_without_a_profile_is_the_default() {
        let rows = explain(&TaskAccess::open());
        assert!(rows.iter().all(|r| r.source == "default"));
        assert_eq!(rows.len(), 13);
    }
}
