//! Whether a GitHub refusal is its rate limit rather than a refused
//! credential: GitHub answers both with 403.
//!
//! Takes the status as a number and headers through a lookup, so every band
//! classifies through this one copy whatever HTTP client it holds.

use chrono::{DateTime, Utc};

const RETRY_AFTER: &str = "retry-after";
const RATE_LIMIT_REMAINING: &str = "x-ratelimit-remaining";
const RATE_LIMIT_RESET: &str = "x-ratelimit-reset";

/// GitHub refused a request for its rate limit, not for access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GithubThrottle {
    /// When GitHub accepts requests again, if it said.
    pub retry_at: Option<DateTime<Utc>>,
}

/// `Some` when a non-success answer is GitHub's primary or secondary rate limit.
///
/// That is a 429, or a 403 with `retry-after`, `x-ratelimit-remaining: 0` or
/// "rate limit" in the body. `header` reads one header by lowercase name.
pub fn github_throttle<'a>(
    status: u16,
    header: impl Fn(&str) -> Option<&'a str>,
    body: &str,
    now: DateTime<Utc>,
) -> Option<GithubThrottle> {
    let limited = status == 429
        || (status == 403
            && (header(RETRY_AFTER).is_some()
                || header(RATE_LIMIT_REMAINING).map(str::trim) == Some("0")
                || body.to_ascii_lowercase().contains("rate limit")));
    limited.then(|| GithubThrottle {
        retry_at: github_retry_at(header, now),
    })
}

/// When GitHub's quota returns: `retry-after` in seconds, else
/// `x-ratelimit-reset` in epoch seconds once `x-ratelimit-remaining` is zero.
///
/// `None` on an answer with quota left, whose reset header is not a refusal's.
pub fn github_retry_at<'a>(
    header: impl Fn(&str) -> Option<&'a str>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let read = |name: &str| header(name).map(str::trim);
    if let Some(seconds) = read(RETRY_AFTER).and_then(|value| value.parse::<i64>().ok()) {
        return Some(now + chrono::Duration::seconds(seconds.max(0)));
    }
    if read(RATE_LIMIT_REMAINING) != Some("0") {
        return None;
    }
    read(RATE_LIMIT_RESET)
        .and_then(|value| value.parse::<i64>().ok())
        .and_then(|epoch| DateTime::from_timestamp(epoch, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    type Headers = Vec<(&'static str, &'static str)>;

    fn lookup(headers: &Headers) -> impl Fn(&str) -> Option<&'static str> + '_ {
        |name| {
            headers
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| *value)
        }
    }

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap()
    }

    fn throttle(status: u16, headers: &Headers, body: &str) -> Option<GithubThrottle> {
        github_throttle(status, lookup(headers), body, now())
    }

    #[test]
    fn a_spent_primary_limit_is_throttled_until_its_reset() {
        let map = vec![
            (RATE_LIMIT_REMAINING, "0"),
            (RATE_LIMIT_RESET, "1800001000"),
        ];

        assert_eq!(
            throttle(403, &map, ""),
            Some(GithubThrottle {
                retry_at: DateTime::from_timestamp(1_800_001_000, 0),
            }),
        );
    }

    #[test]
    fn a_secondary_limit_waits_its_retry_after() {
        let map = vec![(RETRY_AFTER, "60"), (RATE_LIMIT_REMAINING, "12")];

        assert_eq!(
            throttle(403, &map, ""),
            Some(GithubThrottle {
                retry_at: Some(now() + chrono::Duration::seconds(60)),
            }),
        );
    }

    /// GitHub can answer a secondary limit with no timing header at all.
    #[test]
    fn a_403_whose_body_names_a_rate_limit_is_throttled_with_no_known_end() {
        let body = r#"{"message":"You have exceeded a secondary rate limit."}"#;

        assert_eq!(
            throttle(403, &Vec::new(), body),
            Some(GithubThrottle { retry_at: None }),
        );
        assert_eq!(
            throttle(429, &Vec::new(), ""),
            Some(GithubThrottle { retry_at: None }),
        );
    }

    #[test]
    fn a_negative_retry_after_retries_now() {
        let map = vec![(RETRY_AFTER, "-5")];

        assert_eq!(github_retry_at(lookup(&map), now()), Some(now()));
    }

    #[test]
    fn a_permission_refusal_with_quota_left_is_not_throttled() {
        let map = vec![
            (RATE_LIMIT_REMAINING, "4100"),
            (RATE_LIMIT_RESET, "1800000600"),
        ];
        let body = r#"{"message":"Resource not accessible by integration"}"#;

        assert_eq!(throttle(403, &map, body), None);
        assert_eq!(throttle(404, &map, ""), None);
        assert_eq!(github_retry_at(lookup(&map), now()), None);
    }
}
