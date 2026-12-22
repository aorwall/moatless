use moatless_core::change_feed::listing::EnvironmentIdentity;

use super::*;

fn head(position: i64) -> ListingHead {
    ListingHead {
        identity: EnvironmentIdentity::new("7667539899605483559:16384"),
        position,
    }
}

async fn woken(wakes: &mut LinkedThreadWakes) -> bool {
    tokio::time::timeout(Duration::from_millis(100), wakes.next())
        .await
        .is_ok()
}

#[tokio::test(start_paused = true)]
async fn a_link_change_wakes_at_once_and_a_listing_move_at_most_once_per_gap() {
    let (links, links_rx) = watch::channel(Some(3));
    let (listing, listing_rx) = watch::channel(Some(head(10)));
    let mut wakes = LinkedThreadWakes::open(links_rx, listing_rx)
        .await
        .expect("both read");
    assert!(!woken(&mut wakes).await, "the first reads are no change");

    listing.send_replace(Some(head(11)));
    assert!(woken(&mut wakes).await, "a rename or close arrives");
    listing.send_replace(Some(head(12)));
    assert!(!woken(&mut wakes).await, "held for the gap");
    links.send_replace(Some(4));
    assert!(woken(&mut wakes).await, "a link change is never held");

    tokio::time::advance(LINKED_THREAD_LISTING_GAP).await;
    assert!(woken(&mut wakes).await, "the held move after the gap");
    assert!(!woken(&mut wakes).await);
}

fn said(position: i64, count: usize) -> ThreadDetailV2 {
    let messages: Vec<Value> = (0..count)
        .map(|index| json!({ "id": format!("m-{index}"), "text": "Said" }))
        .collect();
    ThreadDetailV2 {
        snapshot: json!({
            "snapshotSequence": snapshot_sequence(ConversationHead { position }),
            "projection": {
                "thread": { "id": "t-1" }, "messages": messages, "turnItems": [],
                "visibleTurnItems": [], "updatedAt": "2026-07-01T10:00:00.000Z"
            }
        }),
        head: ConversationHead { position },
        lineage: crate::projection::Lineage::root("t-1"),
        truncated: false,
    }
}

/// The client drops an event at or below the sequence it holds, and reports
/// the last one it applied when it reconnects.
#[test]
fn a_moves_events_end_at_its_heads_sequence_and_start_past_the_last_one() {
    let (snapshot, held) = thread_snapshot_item(&mut said(1, 1), SnapshotShape::default());
    let mut held = Some(held);

    let items = thread_move_items(&mut held, &mut said(2, 3), Compactions::default());

    let sequences: Vec<i64> = items
        .iter()
        .map(|item| {
            assert_eq!(item["kind"], "event");
            item["sequence"].as_i64().unwrap()
        })
        .collect();
    let head = snapshot_sequence(ConversationHead { position: 2 });
    assert_eq!(sequences, [head - 2, head - 1, head]);
    assert!(sequences[0] > snapshot["snapshotSequence"].as_i64().unwrap());
    assert_eq!(items[0]["event"]["type"], "message.updated");
    assert_eq!(items[0]["event"]["threadId"], "t-1");
    assert_eq!(items[0]["event"]["occurredAt"], "2026-07-01T10:00:00.000Z");
}

#[test]
fn a_move_without_events_is_a_snapshot_the_next_move_builds_on() {
    let mut held = None;
    let unknown = thread_move_items(&mut held, &mut said(1, 2), Compactions::default());
    assert_eq!(unknown[0]["kind"], "snapshot");

    let removed = thread_move_items(&mut held, &mut said(2, 1), Compactions::default());
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0]["kind"], "snapshot");

    let added = thread_move_items(&mut held, &mut said(3, 2), Compactions::default());
    assert!(added.iter().all(|item| item["kind"] == "event"));
}
