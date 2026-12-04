//! The deployment's GitHub sender gate (`GITHUB_SENDER_GATE`), ahead of every
//! Loop's own `ignored_senders`.

use moatless_core::config::GithubSenderGate;
use moatless_ports::identity::ProviderIdentityLink;
use moatless_types::store::StoreError;

/// Senders a [`GithubSenderGate::Linked`] deployment admits.
#[derive(Debug, Default)]
pub(crate) struct SenderGate {
    gate: GithubSenderGate,
    allowed_senders: Vec<String>,
}

impl SenderGate {
    pub(crate) fn new(gate: GithubSenderGate, allowed_senders: Vec<String>) -> Self {
        Self {
            gate,
            allowed_senders,
        }
    }

    /// Why the `event_type` delivery from `sender_login` (GitHub account id
    /// `sender_id`) is dropped, as the ignored outcome's `reason`; `None`
    /// admits it. Decides on the event's own sender, never
    /// `resolve_sender_user`'s PR-author fallback, through which an outsider
    /// commenting on a member's pull request would pass as that member.
    pub(crate) async fn refusal(
        &self,
        event_type: &str,
        sender_login: &str,
        sender_id: &str,
        users: &dyn ProviderIdentityLink,
    ) -> Result<Option<&'static str>, StoreError> {
        // Their sender is the CI app or a pusher, and they open no Task; a
        // check-run trigger is gated by its Loop's `app_ids` instead.
        if self.gate == GithubSenderGate::Off
            || matches!(event_type, "check_run" | "check_suite" | "workflow_run")
        {
            return Ok(None);
        }
        if sender_login.is_empty() {
            return Ok(Some("no_sender"));
        }
        if self
            .allowed_senders
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(sender_login))
        {
            return Ok(None);
        }
        if !sender_id.is_empty() {
            let adapter = super::delivery::ADAPTER;
            if users.user_at(adapter, sender_id).await?.is_some()
                || users
                    .user_who_connected(adapter, sender_id)
                    .await?
                    .is_some()
            {
                return Ok(None);
            }
        }
        // A person's login is freed by a rename and can be registered by
        // anyone, so it links only with no id to check; GitHub reserves the
        // `[bot]` suffix to apps, so a bot user, linked by login, still passes.
        if (sender_id.is_empty() || sender_login.ends_with("[bot]"))
            && users
                .user_with_login(super::delivery::ADAPTER, sender_login)
                .await?
                .is_some()
        {
            return Ok(None);
        }
        Ok(Some("sender_not_linked"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moatless_ports::identity::MockProviderIdentityLink;

    /// `aorwall` (account `609489`) is a person who connected GitHub,
    /// `jacobrask` (`58563`) one linked by sign-in, and `soap-reviewer[bot]` a
    /// bot user linked only by login.
    fn directory() -> MockProviderIdentityLink {
        let mut users = MockProviderIdentityLink::new();
        users.expect_user_with_login().returning(|_, login| {
            Ok(matches!(login, "aorwall" | "soap-reviewer[bot]").then(|| format!("user:{login}")))
        });
        users
            .expect_user_who_connected()
            .returning(|_, id| Ok((id == "609489").then(|| "user:aorwall".to_string())));
        users.expect_user_at().returning(|_, id| {
            Ok(
                (id == "58563").then(|| moatless_ports::identity::LinkedUser {
                    id: uuid::Uuid::nil(),
                    login: "jacobrask".to_string(),
                }),
            )
        });
        users
    }

    fn linked() -> SenderGate {
        SenderGate::new(GithubSenderGate::Linked, vec!["renovate[bot]".into()])
    }

    #[tokio::test]
    async fn a_linked_person_a_bot_user_an_id_linked_person_and_a_listed_login_are_admitted() {
        for (sender, id) in [
            ("aorwall", "609489"),
            ("aorwall", ""),
            ("soap-reviewer[bot]", "2"),
            ("Renovate[bot]", "3"),
            ("jacobrask", "58563"),
        ] {
            assert_eq!(
                linked()
                    .refusal("issue_comment", sender, id, &directory())
                    .await
                    .unwrap(),
                None,
                "{sender}"
            );
        }
    }

    #[tokio::test]
    async fn an_unlinked_or_missing_sender_is_refused() {
        let gate = linked();
        assert_eq!(
            gate.refusal("issue_comment", "outsider", "4", &directory())
                .await
                .unwrap(),
            Some("sender_not_linked")
        );
        assert_eq!(
            gate.refusal("issue_comment", "aorwall", "4", &directory())
                .await
                .unwrap(),
            Some("sender_not_linked"),
            "a linked person's login under another account, as after a rename"
        );
        assert_eq!(
            gate.refusal("pull_request", "", "", &directory())
                .await
                .unwrap(),
            Some("no_sender")
        );
    }

    #[tokio::test]
    async fn the_gate_off_and_ci_events_admit_anyone() {
        let off = SenderGate::default();
        assert_eq!(
            off.refusal(
                "issue_comment",
                "outsider",
                "4",
                &MockProviderIdentityLink::new()
            )
            .await
            .unwrap(),
            None
        );
        for event_type in ["check_run", "check_suite", "workflow_run"] {
            assert_eq!(
                linked()
                    .refusal(
                        event_type,
                        "outsider",
                        "4",
                        &MockProviderIdentityLink::new()
                    )
                    .await
                    .unwrap(),
                None
            );
        }
    }
}
