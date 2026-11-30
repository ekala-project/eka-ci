//! Pure rate-limit policy: parse GitHub's rate-limit response headers and
//! turn them into wait durations. No clocks or I/O here, so every rule is
//! unit-testable; [`super::RateLimitState`] applies the results.
//!
//! See <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>.

use std::time::Duration;

use http::{HeaderMap, StatusCode};

/// Upper bound on any single wait. A primary limit can be up to an hour
/// from its reset; we wait at most this long, then probe again.
pub(crate) const MAX_BACKOFF: Duration = Duration::from_secs(10 * 60);
/// Lower bound on a rate-limit backoff, so a `retry-after: 0` still pauses.
pub(crate) const MIN_BACKOFF: Duration = Duration::from_secs(1);
/// GitHub's guidance for secondary limits without `retry-after`: wait at
/// least a minute, then back off exponentially.
pub(crate) const SECONDARY_BASE_BACKOFF: Duration = Duration::from_secs(60);
/// Upper bound on the spacing between requests while pacing.
pub(crate) const MAX_PACE: Duration = Duration::from_secs(30);
/// Start pacing once less than 1/N of the budget is left.
const LOW_WATERMARK_DIVISOR: u64 = 10;
/// Cap on the exponent of the secondary-limit backoff (60s * 2^4 = 16min,
/// itself clamped to [`MAX_BACKOFF`]).
const MAX_BACKOFF_DOUBLINGS: u32 = 4;

/// The rate-limit related headers of one GitHub response.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RateLimitHeaders {
    /// `x-ratelimit-limit`: requests allowed per window.
    pub limit: Option<u64>,
    /// `x-ratelimit-remaining`: requests left in the window.
    pub remaining: Option<u64>,
    /// `x-ratelimit-reset`: window reset, in UTC epoch seconds.
    pub reset_epoch: Option<u64>,
    /// `retry-after`: seconds to wait (secondary limits, 429s).
    pub retry_after_secs: Option<u64>,
    /// `x-ratelimit-resource`: budget the request counted against
    /// (`core`, `graphql`, ...).
    pub resource: Option<String>,
}

impl RateLimitHeaders {
    pub(crate) fn from_headers(headers: &HeaderMap) -> Self {
        Self {
            limit: header_u64(headers, "x-ratelimit-limit"),
            remaining: header_u64(headers, "x-ratelimit-remaining"),
            reset_epoch: header_u64(headers, "x-ratelimit-reset"),
            retry_after_secs: header_u64(headers, "retry-after"),
            resource: headers
                .get("x-ratelimit-resource")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
        }
    }
}

/// Parse a header as an unsigned integer. GitHub sends `retry-after` as
/// delay-seconds; an HTTP-date form is ignored (treated as absent).
fn header_u64(headers: &HeaderMap, name: &str) -> Option<u64> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

/// Whether a response is a rate-limit rejection we can recognise from the
/// status and headers alone: any 429, or a 403 carrying `retry-after` or
/// `x-ratelimit-remaining: 0`. A 403 with neither is indistinguishable
/// from a permission error here; the caller inspects the error message.
pub(crate) fn is_rate_limited(status: StatusCode, headers: &RateLimitHeaders) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN
            && (headers.retry_after_secs.is_some() || headers.remaining == Some(0)))
}

/// How long to stop sending after a rate-limit rejection. `consecutive`
/// counts earlier rejections in a row (0 for the first).
///
/// Order follows GitHub's guidance: `retry-after` if present, else the
/// primary window reset when the budget is exhausted, else an exponential
/// backoff starting at one minute.
pub(crate) fn limited_backoff(
    headers: &RateLimitHeaders,
    now_epoch: u64,
    consecutive: u32,
) -> Duration {
    if let Some(secs) = headers.retry_after_secs {
        return clamp_backoff(Duration::from_secs(secs));
    }
    if let Some(wait) = exhausted_wait(headers, now_epoch) {
        return wait;
    }
    exponential_backoff(consecutive)
}

/// Exponential backoff for rate limits that carry no timing headers.
pub(crate) fn exponential_backoff(consecutive: u32) -> Duration {
    let factor = 1u32 << consecutive.min(MAX_BACKOFF_DOUBLINGS);
    clamp_backoff(SECONDARY_BASE_BACKOFF * factor)
}

/// When the primary budget is used up (`remaining == 0`), the wait until
/// the window resets (plus a second of clock-skew slack).
pub(crate) fn exhausted_wait(headers: &RateLimitHeaders, now_epoch: u64) -> Option<Duration> {
    if headers.remaining != Some(0) {
        return None;
    }
    let reset = headers.reset_epoch?;
    let secs = reset.saturating_sub(now_epoch).saturating_add(1);
    Some(clamp_backoff(Duration::from_secs(secs)))
}

/// Proactive spacing between requests. Zero while more than a tenth of
/// the budget is left; below that, the remaining requests are spread
/// evenly over the rest of the window (capped at [`MAX_PACE`]).
pub(crate) fn pace_interval(headers: &RateLimitHeaders, now_epoch: u64) -> Duration {
    let (Some(remaining), Some(limit), Some(reset)) =
        (headers.remaining, headers.limit, headers.reset_epoch)
    else {
        return Duration::ZERO;
    };
    if limit == 0 || remaining == 0 || remaining.saturating_mul(LOW_WATERMARK_DIVISOR) > limit {
        // Exhaustion (remaining == 0) is a block, handled by `exhausted_wait`.
        return Duration::ZERO;
    }
    let window = reset.saturating_sub(now_epoch);
    Duration::from_secs_f64(window as f64 / remaining as f64).min(MAX_PACE)
}

fn clamp_backoff(wait: Duration) -> Duration {
    wait.clamp(MIN_BACKOFF, MAX_BACKOFF)
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use super::*;

    const NOW: u64 = 1_700_000_000;

    fn headers(limit: u64, remaining: u64, reset_in: u64) -> RateLimitHeaders {
        RateLimitHeaders {
            limit: Some(limit),
            remaining: Some(remaining),
            reset_epoch: Some(NOW + reset_in),
            ..Default::default()
        }
    }

    #[test]
    fn parses_headers() {
        let mut map = HeaderMap::new();
        map.insert("x-ratelimit-limit", HeaderValue::from_static("5000"));
        map.insert("x-ratelimit-remaining", HeaderValue::from_static("42"));
        map.insert("x-ratelimit-reset", HeaderValue::from_static("1700000600"));
        map.insert("retry-after", HeaderValue::from_static(" 30 "));
        map.insert("x-ratelimit-resource", HeaderValue::from_static("graphql"));
        let parsed = RateLimitHeaders::from_headers(&map);
        assert_eq!(parsed.limit, Some(5000));
        assert_eq!(parsed.remaining, Some(42));
        assert_eq!(parsed.reset_epoch, Some(1_700_000_600));
        assert_eq!(parsed.retry_after_secs, Some(30));
        assert_eq!(parsed.resource.as_deref(), Some("graphql"));
    }

    #[test]
    fn http_date_retry_after_is_ignored() {
        let mut map = HeaderMap::new();
        map.insert(
            "retry-after",
            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        assert_eq!(RateLimitHeaders::from_headers(&map).retry_after_secs, None);
    }

    #[test]
    fn classifies_rate_limited_responses() {
        let none = RateLimitHeaders::default();
        assert!(is_rate_limited(StatusCode::TOO_MANY_REQUESTS, &none));
        // Plain 403 without rate-limit headers: a permission error.
        assert!(!is_rate_limited(StatusCode::FORBIDDEN, &none));
        assert!(is_rate_limited(
            StatusCode::FORBIDDEN,
            &headers(5000, 0, 60)
        ));
        let secondary = RateLimitHeaders {
            retry_after_secs: Some(60),
            ..headers(5000, 4000, 60)
        };
        assert!(is_rate_limited(StatusCode::FORBIDDEN, &secondary));
        assert!(!is_rate_limited(StatusCode::OK, &headers(5000, 0, 60)));
    }

    #[test]
    fn retry_after_takes_precedence() {
        let h = RateLimitHeaders {
            retry_after_secs: Some(45),
            ..headers(5000, 0, 3000)
        };
        assert_eq!(limited_backoff(&h, NOW, 3), Duration::from_secs(45));
    }

    #[test]
    fn retry_after_is_clamped() {
        let zero = RateLimitHeaders {
            retry_after_secs: Some(0),
            ..Default::default()
        };
        assert_eq!(limited_backoff(&zero, NOW, 0), MIN_BACKOFF);
        let huge = RateLimitHeaders {
            retry_after_secs: Some(86_400),
            ..Default::default()
        };
        assert_eq!(limited_backoff(&huge, NOW, 0), MAX_BACKOFF);
    }

    #[test]
    fn exhausted_budget_waits_for_reset() {
        let h = headers(5000, 0, 120);
        assert_eq!(limited_backoff(&h, NOW, 0), Duration::from_secs(121));
        assert_eq!(exhausted_wait(&h, NOW), Some(Duration::from_secs(121)));
        // Reset far away: bounded.
        assert_eq!(
            exhausted_wait(&headers(5000, 0, 3000), NOW),
            Some(MAX_BACKOFF)
        );
        // Reset already passed (clock skew): minimal wait.
        let past = RateLimitHeaders {
            reset_epoch: Some(NOW - 10),
            ..headers(5000, 0, 0)
        };
        assert_eq!(exhausted_wait(&past, NOW), Some(MIN_BACKOFF));
        assert_eq!(exhausted_wait(&headers(5000, 1, 120), NOW), None);
    }

    #[test]
    fn secondary_without_headers_backs_off_exponentially() {
        let none = RateLimitHeaders::default();
        assert_eq!(limited_backoff(&none, NOW, 0), Duration::from_secs(60));
        assert_eq!(limited_backoff(&none, NOW, 1), Duration::from_secs(120));
        assert_eq!(limited_backoff(&none, NOW, 2), Duration::from_secs(240));
        assert_eq!(limited_backoff(&none, NOW, 3), Duration::from_secs(480));
        assert_eq!(limited_backoff(&none, NOW, 4), MAX_BACKOFF);
        assert_eq!(limited_backoff(&none, NOW, 31), MAX_BACKOFF);
        assert_eq!(exponential_backoff(u32::MAX), MAX_BACKOFF);
    }

    #[test]
    fn no_pacing_with_plenty_of_budget() {
        assert_eq!(
            pace_interval(&headers(5000, 4000, 3600), NOW),
            Duration::ZERO
        );
        assert_eq!(
            pace_interval(&headers(5000, 501, 3600), NOW),
            Duration::ZERO
        );
        assert_eq!(
            pace_interval(&RateLimitHeaders::default(), NOW),
            Duration::ZERO
        );
        assert_eq!(pace_interval(&headers(0, 0, 3600), NOW), Duration::ZERO);
    }

    #[test]
    fn paces_when_budget_is_low() {
        // 500 left of 5000 (10%), 1000s to reset: one request per 2s.
        assert_eq!(
            pace_interval(&headers(5000, 500, 1000), NOW),
            Duration::from_secs(2)
        );
        // Very few left with a long window: capped.
        assert_eq!(pace_interval(&headers(5000, 10, 3600), NOW), MAX_PACE);
        // Exhausted is a block, not a pace.
        assert_eq!(pace_interval(&headers(5000, 0, 3600), NOW), Duration::ZERO);
        // Window already over: no spacing needed.
        assert_eq!(pace_interval(&headers(5000, 100, 0), NOW), Duration::ZERO);
    }
}
