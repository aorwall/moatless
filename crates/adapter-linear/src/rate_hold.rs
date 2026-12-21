//! Linear credentials whose rate budget Linear reported spent, held until its
//! reset so no call spends a request on a certain refusal.
//!
//! Process-wide, deliberately rather than on [`crate::agent_api::LinearAgentApi`]:
//! a client is built per call along many paths, so a hold on one client would
//! be forgotten by the next.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};

use chrono::{DateTime, Duration, Utc};
use reqwest::header::HeaderMap;
use serde_json::Value;

/// The shortest hold. Linear's buckets refill continuously, so the deficit
/// alone is often a second or two, after which the waiting polls drain the
/// refill at once and Loop writes find it spent again.
const FLOOR: Duration = Duration::seconds(60);
/// The longest: each of Linear's budgets is per hour.
const CEILING: Duration = Duration::hours(1);

static HOLDS: LazyLock<Mutex<HashMap<String, DateTime<Utc>>>> = LazyLock::new(Default::default);

/// When the hold on `credential` ends, if one is in force at `now`.
pub(crate) fn held_until(credential: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let mut holds = HOLDS.lock().unwrap_or_else(PoisonError::into_inner);
    holds.retain(|_, until| *until > now);
    holds.get(credential).copied()
}

/// Hold `credential` until `until`, or longer if a hold already runs past it.
pub(crate) fn hold(credential: &str, until: DateTime<Utc>) {
    let mut holds = HOLDS.lock().unwrap_or_else(PoisonError::into_inner);
    let held = holds.entry(credential.to_string()).or_insert(until);
    *held = (*held).max(until);
}

/// Whether `errors` carries Linear's `RATELIMITED` code.
pub(crate) fn is_rate_limited(errors: &[Value]) -> bool {
    errors.iter().any(|error| {
        error.pointer("/extensions/code").and_then(Value::as_str) == Some("RATELIMITED")
    })
}

/// When a refusal answered at `now` with `headers` and `errors` ends, between
/// [`FLOOR`] and [`CEILING`] from `now`.
///
/// Linear names the reset of the bucket it refused in a
/// `X-RateLimit-{Complexity,Requests}-Reset` header (UTC epoch ms); without
/// one, the time the error's `rateLimitResult` deficit takes to refill.
pub(crate) fn reset_of(headers: &HeaderMap, errors: &[Value], now: DateTime<Utc>) -> DateTime<Utc> {
    let header = |name: &str| {
        headers
            .get(name)?
            .to_str()
            .ok()?
            .trim()
            .parse::<i64>()
            .ok()
            .and_then(DateTime::from_timestamp_millis)
    };
    let complexity = errors.iter().any(|error| {
        error
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|message| message.contains("complexity"))
    });
    let (first, second) = if complexity {
        ("x-ratelimit-complexity-reset", "x-ratelimit-requests-reset")
    } else {
        ("x-ratelimit-requests-reset", "x-ratelimit-complexity-reset")
    };
    let reported = header(first)
        .or_else(|| header(second))
        .or_else(|| errors.iter().find_map(|error| refill(error, now)));
    reported.unwrap_or(now).clamp(now + FLOOR, now + CEILING)
}

/// `now` plus the time `rateLimitResult`'s deficit takes to refill at its
/// `limit` per `duration` (ms).
fn refill(error: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let result = error.pointer("/extensions/meta/rateLimitResult")?;
    let number = |field: &str| result.get(field).and_then(Value::as_i64);
    let (requested, remaining) = (number("requested")?, number("remaining")?);
    let (limit, duration) = (number("limit")?, number("duration")?);
    if limit <= 0 {
        return None;
    }
    let deficit = requested.saturating_sub(remaining).max(0);
    let wait_ms = deficit.saturating_mul(duration) / limit;
    Some(now + Duration::milliseconds(wait_ms.min(CEILING.num_milliseconds())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spent(message: &str, remaining: u64) -> Vec<Value> {
        vec![json!({
            "message": message,
            "extensions": { "code": "RATELIMITED", "meta": { "rateLimitResult": {
                "requested": 1422, "remaining": remaining, "duration": 3_600_000, "limit": 2_000_000,
            }}},
        })]
    }

    fn headers(pairs: &[(&'static str, i64)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(*name, value.to_string().parse().expect("a header value"));
        }
        headers
    }

    #[test]
    fn the_refused_buckets_reset_header_ends_the_hold() {
        let now = Utc::now();
        let complexity = now + Duration::minutes(7);
        let requests = now + Duration::minutes(40);
        let both = headers(&[
            (
                "x-ratelimit-complexity-reset",
                complexity.timestamp_millis(),
            ),
            ("x-ratelimit-requests-reset", requests.timestamp_millis()),
        ]);

        let held = reset_of(&both, &spent("Only 2000000 complexity points", 625), now);
        assert_eq!(held.timestamp_millis(), complexity.timestamp_millis());
        let held = reset_of(&both, &spent("Only 5000 requests are allowed", 0), now);
        assert_eq!(held.timestamp_millis(), requests.timestamp_millis());
    }

    #[test]
    fn without_a_header_the_deficit_refills_within_the_floor_and_ceiling() {
        let now = Utc::now();
        let none = HeaderMap::new();

        assert_eq!(reset_of(&none, &spent("complexity", 625), now), now + FLOOR);
        let far = vec![
            json!({ "extensions": { "code": "RATELIMITED", "meta": { "rateLimitResult": {
                "requested": 3_000_000, "remaining": 0, "duration": 3_600_000, "limit": 2_000_000,
            }}}}),
        ];
        assert_eq!(reset_of(&none, &far, now), now + CEILING);
    }

    #[test]
    fn a_hold_ends_at_its_latest_reset() {
        let now = Utc::now();
        let credential = "rate_hold::tests a_hold_ends_at_its_latest_reset";
        hold(credential, now + Duration::minutes(5));
        hold(credential, now + Duration::minutes(2));

        assert_eq!(
            held_until(credential, now),
            Some(now + Duration::minutes(5))
        );
        assert_eq!(held_until(credential, now + Duration::minutes(5)), None);
    }
}
