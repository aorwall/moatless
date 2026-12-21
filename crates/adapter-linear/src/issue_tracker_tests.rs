use super::*;

fn query() -> IssueListQuery {
    IssueListQuery {
        scope: "sp".to_string(),
        state: IssueStateFilter::Open,
        involvement: IssueInvolvement::All,
        query: None,
        labels: Vec::new(),
        assignee: None,
        sort: IssueSort::Updated,
        limit: 50,
        after: None,
    }
}

#[test]
fn an_identifier_is_a_team_key_and_a_number() {
    assert_eq!(parse_identifier(" sp-12 ").as_deref(), Some("SP-12"));
    assert_eq!(parse_identifier("SP-012"), None);
    assert_eq!(parse_identifier("SP"), None);
    assert_eq!(parse_identifier("12-SP"), None);
}

#[test]
fn a_query_carries_only_the_fragments_it_spreads() {
    let list = with_fragments(LIST_QUERY);
    for used in [
        "fragment I ",
        "fragment U ",
        "fragment B ",
        "fragment S ",
        "fragment L ",
        "fragment P ",
    ] {
        assert!(list.contains(used), "{used} missing");
    }
    assert!(!list.contains("fragment C "));

    let user = with_fragments(USER_QUERY);
    assert!(user.contains("fragment U "));
    assert!(!user.contains("fragment I "));
}

#[test]
fn every_query_defines_each_fragment_it_spreads_and_no_other() {
    for query in [
        LIST_QUERY,
        DETAIL_QUERY,
        COMMENTS_QUERY,
        USER_QUERY,
        TEAM_EXISTS_QUERY,
        ORGANIZATION_QUERY,
        TEAM_QUERY,
    ] {
        let document = with_fragments(query);
        let spread: Vec<&str> = spreads(&document).collect();
        for name in &spread {
            assert!(
                document.contains(&format!("fragment {name} on ")),
                "`...{name}` has no definition in {document}"
            );
        }
        for (name, _) in FRAGMENTS {
            if document.contains(&format!("fragment {name} on ")) {
                assert!(
                    spread.contains(&name),
                    "unused fragment {name} in {document}"
                );
            }
        }
    }
}

#[test]
fn an_open_listing_filters_on_the_team_and_excludes_closed_state_types() {
    let filter = list_filter(&query(), None).unwrap();
    assert_eq!(filter["team"], json!({ "key": { "eq": "SP" } }));
    assert_eq!(
        filter["state"],
        json!({ "type": { "nin": CLOSED_STATE_TYPES } })
    );
    assert!(filter.get("assignee").is_none());
}

#[test]
fn an_involvement_needs_the_viewers_linear_user() {
    let assigned = IssueListQuery {
        involvement: IssueInvolvement::Assigned,
        ..query()
    };
    assert!(matches!(
        list_filter(&assigned, None),
        Err(IssueTrackerError::Refused(_))
    ));
    let filter = list_filter(&assigned, Some("user-9")).unwrap();
    assert_eq!(filter["assignee"], json!({ "id": { "eq": "user-9" } }));
}

#[test]
fn a_text_query_that_names_a_number_also_matches_it() {
    let searched = IssueListQuery {
        query: Some("SP-12".to_string()),
        ..query()
    };
    let filter = list_filter(&searched, None).unwrap();
    assert_eq!(filter["or"][2], json!({ "number": { "eq": 12 } }));
}

fn linear_state(id: &str, kind: &str) -> LinearState {
    LinearState {
        id: id.to_string(),
        name: id.to_string(),
        kind: kind.to_string(),
        position: None,
    }
}

#[test]
fn a_move_into_a_closed_state_is_a_close_event() {
    let entry = LinearHistoryEntry {
        id: "h1".to_string(),
        created_at: "2026-11-01T09:00:00Z".to_string(),
        actor: None,
        bot_actor: None,
        from_state: Some(linear_state("Todo", "unstarted")),
        to_state: Some(linear_state("Done", "completed")),
        from_assignee: None,
        to_assignee: None,
        added_labels: None,
        removed_labels: None,
        from_title: None,
        to_title: None,
    };
    let events = events(&[entry]);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "closed");
    assert_eq!(events[0].detail.as_deref(), Some("Done"));
}

#[test]
fn only_a_github_pull_request_attachment_is_a_linked_pull_request() {
    let attachment = |url: &str, status: &str| LinearAttachment {
        url: url.to_string(),
        title: String::new(),
        metadata: json!({ "status": status }),
    };
    let linked = linked_pull_requests(&[
        attachment("https://github.com/acme/app/pull/7", "merged"),
        attachment("https://github.com/acme/app/issues/8", "open"),
        attachment("https://github.com/acme/app/pull/7", "merged"),
    ]);
    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0].repository, "acme/app");
    assert_eq!(linked[0].number, 7);
    assert_eq!(linked[0].state, "merged");
}

/// The log line for `Failed` is the only place a transport failure's cause
/// shows: reqwest's own `Display` stops at "error sending request".
#[tokio::test]
async fn an_unreachable_linear_keeps_its_root_cause_in_the_failure() {
    let err: AdapterError = SharedAdapterError::provider_unreachable(
        "Linear request",
        moatless_adapter_model::test_support::transport_error().await,
    )
    .into();
    let chain = moatless_adapter_model::test_support::source_chain(&err);
    let root = chain.last().expect("reqwest keeps a source").clone();

    let IssueTrackerError::Failed(cause) = tracker_error(err) else {
        panic!("an unreachable provider is this deployment's failure");
    };

    assert!(cause.contains(&root), "{cause:?} lacks {root:?}");
    assert_eq!(cause.matches(&chain[0]).count(), 1, "{cause:?}");
}

/// A client whose whole API host is `base`, with a token that never needs
/// refreshing, so only the query under test reaches the stub.
fn api_at(base: &str) -> LinearAgentApi {
    let mut tokens = moatless_ports::identity::MockAppCredentials::new();
    tokens.expect_app_token().returning(|_| {
        Ok(Some(moatless_ports::identity::AppToken {
            access_token: "lin_test".into(),
            refresh_token: None,
            token_type: None,
            expires_at: Some(chrono::Utc::now() + chrono::Duration::days(1)),
            metadata: None,
        }))
    });
    LinearAgentApi::with_base_url(
        crate::agent_api::http_client(moatless_core::config::HttpConfig::default().linear),
        Arc::new(tokens),
        "test-org".to_string(),
        None,
        None,
        base,
    )
}

async fn linear_answering_sp_1() -> moatless_adapter_model::test_support::ProviderStub {
    moatless_adapter_model::test_support::ProviderStub::start(|_| {
        json!({ "data": { "issue": {
            "id": "i-1", "identifier": "SP-1", "title": "Issue", "url": "https://linear.app/a/issue/SP-1",
            "description": null, "createdAt": "2026-12-01T09:00:00Z", "updatedAt": "2026-12-01T09:00:00Z",
            "completedAt": null, "canceledAt": null,
            "state": { "id": "s-1", "name": "Todo", "type": "unstarted", "position": 1.0 },
            "team": { "key": "SP", "states": { "nodes": [] } },
            "creator": null, "botActor": null, "assignee": null,
            "labels": { "nodes": [] },
            "comments": { "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } },
            "attachments": { "nodes": [] },
            "history": { "nodes": [] },
        }}})
    })
    .await
}

/// Every T3 client polls each linked issue: a poll inside the window must not
/// spend the connection's Linear budget again.
#[tokio::test]
async fn a_detail_read_is_shared_across_callers_until_an_explicit_refresh() {
    let stub = linear_answering_sp_1().await;
    let api = api_at(stub.base_url());
    let reads = SharedReads::new(crate::issue_reads::DETAIL_TTL);

    let first = shared_detail(&reads, &api, "conn-1", "sp", "SP-1", false)
        .await
        .expect("the detail reads");
    let polled = shared_detail(&reads, &api, "conn-1", "SP", "SP-1", false)
        .await
        .expect("the detail reads");
    assert_eq!(first, polled);
    assert_eq!(
        stub.requests().len(),
        1,
        "a poll inside the window reached Linear"
    );

    shared_detail(&reads, &api, "conn-2", "SP", "SP-1", false)
        .await
        .expect("the detail reads");
    assert_eq!(
        stub.requests().len(),
        2,
        "another connection's read was shared"
    );

    shared_detail(&reads, &api, "conn-1", "SP", "SP-1", true)
        .await
        .expect("the detail reads");
    assert_eq!(
        stub.requests().len(),
        3,
        "a refresh was served from the window"
    );
}

#[tokio::test]
async fn a_failed_detail_read_is_not_shared() {
    let stub = moatless_adapter_model::test_support::ProviderStub::start(|_| {
        json!({ "errors": [{ "message": "Internal server error", "extensions": { "code": "INTERNAL_SERVER_ERROR", "statusCode": 500 } }] })
    })
    .await;
    let api = api_at(stub.base_url());
    let reads = SharedReads::new(crate::issue_reads::DETAIL_TTL);

    for _ in 0..2 {
        assert!(matches!(
            shared_detail(&reads, &api, "conn-1", "SP", "SP-1", false).await,
            Err(IssueTrackerError::Failed(_))
        ));
    }
    assert_eq!(stub.requests().len(), 2);
}

/// While Linear's budget is spent, a panel already showing the issue keeps
/// its last read rather than an error.
#[tokio::test]
async fn a_spent_budget_serves_the_last_detail_read_or_says_when_to_retry() {
    let answering = linear_answering_sp_1().await;
    let spent = moatless_adapter_model::test_support::ProviderStub::start(|_| {
        json!({ "errors": [{ "message": "Rate limit exceeded", "extensions": { "code": "RATELIMITED" } }] })
    })
    .await;
    let expired = SharedReads::new(std::time::Duration::ZERO);
    let read = shared_detail(
        &expired,
        &api_at(answering.base_url()),
        "conn-1",
        "SP",
        "SP-1",
        false,
    )
    .await
    .expect("the detail reads");

    let held = shared_detail(
        &expired,
        &api_at(spent.base_url()),
        "conn-1",
        "SP",
        "SP-1",
        false,
    )
    .await
    .expect("the last read is served while Linear refuses");
    assert_eq!(held, read);

    let unread = shared_detail(
        &expired,
        &api_at(spent.base_url()),
        "conn-1",
        "SP",
        "SP-2",
        false,
    )
    .await;
    let Err(IssueTrackerError::RateLimited { retry_at }) = unread else {
        panic!("an issue never read answers as rate limited, got {unread:?}");
    };
    assert!(retry_at.is_some_and(|at| at > chrono::Utc::now()));
}

/// Linear charges each connection's fields `first` times over, so these sizes
/// are the cost of the read every T3 client polls. 350 cost 1,422 points.
#[test]
fn a_detail_read_asks_for_at_most_140_rows_across_its_connections() {
    let document = with_fragments(DETAIL_QUERY);
    let literal: i64 = document
        .match_indices("first: ")
        .filter_map(|(at, _)| {
            let rest = &document[at + 7..];
            let end = rest.find(|c: char| !c.is_ascii_digit())?;
            rest[..end].parse::<i64>().ok()
        })
        .sum();
    assert_eq!(document.matches("first: $comments").count(), 1);
    assert!(
        literal + COMMENTS_PAGE <= 140,
        "{literal} + {COMMENTS_PAGE}"
    );
}
