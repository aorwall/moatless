//! Linear reads shared across callers for a short window, so every T3 client
//! polling a linked issue costs the connection's rate budget one read per
//! window rather than one per poll.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Twice T3's own `IssueService` window: each replica reads every polled issue
/// once per window, and each read costs a few hundred of the connection's
/// 2,000,000 complexity points an hour.
pub(crate) const DETAIL_TTL: Duration = Duration::from_secs(60);
/// The oldest read served while Linear refuses for its budget: one budget
/// window.
pub(crate) const STALE_LIMIT: Duration = Duration::from_hours(1);
/// Who a person is in Linear changes far less often than an issue does.
pub(crate) const VIEWER_TTL: Duration = Duration::from_mins(5);
/// Entries held before the oldest is dropped.
const CAPACITY: usize = 512;

/// Successful reads by key, each served until `ttl` after it was made.
///
/// A key must name the connection the read went through: connections are
/// listed per viewer, so a key without one hands a read to a viewer who
/// cannot see that connection.
pub(crate) struct SharedReads<V> {
    ttl: Duration,
    entries: Mutex<HashMap<String, (Instant, V)>>,
}

impl<V: Clone> SharedReads<V> {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// The read stored under `key`, when it is younger than the TTL at `now`.
    pub(crate) fn get(&self, key: &str, now: Instant) -> Option<V> {
        self.get_within(key, self.ttl, now)
    }

    /// The read stored under `key`, when it is younger than `age` at `now`.
    pub(crate) fn get_within(&self, key: &str, age: Duration, now: Instant) -> Option<V> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let (made, value) = entries.get(key)?;
        (now.saturating_duration_since(*made) < age).then(|| value.clone())
    }

    /// Store `value`, read at `now`, under `key`.
    pub(crate) fn put(&self, key: String, value: V, now: Instant) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.len() >= CAPACITY && !entries.contains_key(&key) {
            entries.retain(|_, (made, _)| now.saturating_duration_since(*made) < self.ttl);
            if entries.len() >= CAPACITY
                && let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, (made, _))| *made)
                    .map(|(key, _)| key.clone())
            {
                entries.remove(&oldest);
            }
        }
        entries.insert(key, (now, value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_is_shared_until_its_ttl_and_not_after() {
        let reads = SharedReads::new(DETAIL_TTL);
        let made = Instant::now();
        reads.put("conn SP SP-1".to_string(), 1, made);

        assert_eq!(
            reads.get("conn SP SP-1", made + Duration::from_secs(29)),
            Some(1)
        );
        assert_eq!(reads.get("conn SP SP-1", made + DETAIL_TTL), None);
        assert_eq!(reads.get("other SP SP-1", made), None);
    }

    #[test]
    fn a_full_store_drops_its_oldest_read_for_a_new_one() {
        let reads = SharedReads::new(DETAIL_TTL);
        let start = Instant::now();
        for index in 0..CAPACITY {
            let at = start + Duration::from_millis(u64::try_from(index).unwrap_or(0));
            reads.put(format!("key-{index}"), index, at);
        }
        let now = start + Duration::from_secs(1);
        reads.put("new".to_string(), CAPACITY, now);

        assert_eq!(reads.get("key-0", now), None);
        assert_eq!(reads.get("key-1", now), Some(1));
        assert_eq!(reads.get("new", now), Some(CAPACITY));
    }
}
