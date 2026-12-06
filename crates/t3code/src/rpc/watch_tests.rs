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
