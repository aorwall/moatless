//! Joining a parent's thread group on creation.

use super::*;

fn grouping_service(expect: impl FnOnce(&mut MockTaskDao)) -> TaskCreationService {
    let mut tasks = MockTaskDao::new();
    tasks.expect_exists_by_short_id().returning(|_| Ok(false));
    tasks.expect_insert_task().returning(|_, _, _| Ok(()));
    expect(&mut tasks);
    let mut relations = MockTaskRelationDao::new();
    relations.expect_insert().returning(|_| Ok(()));
    let mut starter = MockStarter::new();
    starter.expect_start().returning(|_| Ok(()));
    service_with(
        tasks,
        joiner_never(),
        relations,
        crate::task::fork::MockTaskForkDao::new(),
        starter,
        preflight_ok(),
        Arc::new(RecordingPublisher::new()),
    )
}

fn fork_of_parent_1(side_chat: bool) -> NewTaskRequest {
    let mut req = sample_request();
    req.forked_from = Some(ForkedFrom {
        side_chat,
        source_task_id: "parent-1".into(),
        at_turn: None,
        source_event_id: None,
    });
    req
}

#[tokio::test]
async fn a_child_or_fork_joins_its_parents_group_for_its_creator() {
    for req in [
        {
            let mut req = sample_request();
            req.parent = Some(CreatedByParent {
                parent_task_id: "parent-1".into(),
                context: serde_json::json!({}),
            });
            req
        },
        fork_of_parent_1(false),
    ] {
        let svc = grouping_service(|tasks| {
            tasks
                .expect_group_with_parent()
                .withf(|user, _, parent| user == "user1" && parent == "parent-1")
                .times(1)
                .returning(|_, _, _| Ok(None));
        });
        svc.create(req, empty_payload, no_message).await.unwrap();
    }
}

#[tokio::test]
async fn a_side_chat_or_a_loops_task_joins_no_group() {
    let mut loop_child = fork_of_parent_1(false);
    loop_child.loop_id = Some("loop-1".into());
    for req in [fork_of_parent_1(true), loop_child, sample_request()] {
        let svc = grouping_service(|tasks| {
            tasks.expect_group_with_parent().never();
        });
        svc.create(req, empty_payload, no_message).await.unwrap();
    }
}
