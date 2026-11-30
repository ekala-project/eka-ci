use super::*;

const NOW_EPOCH: u64 = 1_700_000_000;

fn headers(limit: u64, remaining: u64, reset_in: u64) -> RateLimitHeaders {
    RateLimitHeaders {
        limit: Some(limit),
        remaining: Some(remaining),
        reset_epoch: Some(NOW_EPOCH + reset_in),
        ..Default::default()
    }
}

#[test]
fn healthy_budget_never_waits() {
    let state = RateLimitState::new();
    let now = Instant::now();
    state.observe(StatusCode::OK, &headers(5000, 4999, 3600), now, NOW_EPOCH);
    assert_eq!(state.reserve("core", now), Duration::ZERO);
    assert_eq!(state.reserve("core", now), Duration::ZERO);
}

#[test]
fn retry_after_blocks_every_resource() {
    let state = RateLimitState::new();
    let now = Instant::now();
    let h = RateLimitHeaders {
        retry_after_secs: Some(30),
        ..Default::default()
    };
    state.observe(StatusCode::TOO_MANY_REQUESTS, &h, now, NOW_EPOCH);
    assert_eq!(state.reserve("core", now), Duration::from_secs(30));
    assert_eq!(state.reserve("graphql", now), Duration::from_secs(30));
    let later = now + Duration::from_secs(31);
    assert_eq!(state.reserve("core", later), Duration::ZERO);
}

#[test]
fn exhausted_success_blocks_until_reset() {
    let state = RateLimitState::new();
    let now = Instant::now();
    state.observe(StatusCode::OK, &headers(5000, 0, 59), now, NOW_EPOCH);
    assert_eq!(state.reserve("core", now), Duration::from_secs(60));
}

#[test]
fn low_budget_spaces_requests() {
    let state = RateLimitState::new();
    let now = Instant::now();
    // 100 left, 200s to reset: 2s apart.
    state.observe(StatusCode::OK, &headers(5000, 100, 200), now, NOW_EPOCH);
    assert_eq!(state.reserve("core", now), Duration::ZERO);
    assert_eq!(state.reserve("core", now), Duration::from_secs(2));
    assert_eq!(state.reserve("core", now), Duration::from_secs(4));
    // Other budgets are unaffected.
    assert_eq!(state.reserve("graphql", now), Duration::ZERO);
    // Budget recovers: pacing stops.
    state.observe(StatusCode::OK, &headers(5000, 5000, 3600), now, NOW_EPOCH);
    assert_eq!(state.reserve("core", now), Duration::ZERO);
}

#[test]
fn consecutive_secondary_limits_grow_until_success() {
    let state = RateLimitState::new();
    let none = RateLimitHeaders::default();
    let t0 = Instant::now();
    state.observe(StatusCode::TOO_MANY_REQUESTS, &none, t0, NOW_EPOCH);
    assert_eq!(state.reserve("core", t0), Duration::from_secs(60));
    let t1 = t0 + Duration::from_secs(60);
    state.observe(StatusCode::TOO_MANY_REQUESTS, &none, t1, NOW_EPOCH);
    assert_eq!(state.reserve("core", t1), Duration::from_secs(120));
    let t2 = t1 + Duration::from_secs(120);
    state.observe(StatusCode::OK, &none, t2, NOW_EPOCH);
    state.observe(StatusCode::TOO_MANY_REQUESTS, &none, t2, NOW_EPOCH);
    assert_eq!(state.reserve("core", t2), Duration::from_secs(60));
}

#[test]
fn ensure_backoff_reuses_active_block() {
    let state = RateLimitState::new();
    let now = Instant::now();
    let h = RateLimitHeaders {
        retry_after_secs: Some(90),
        ..Default::default()
    };
    state.observe(StatusCode::FORBIDDEN, &h, now, NOW_EPOCH);
    let later = now + Duration::from_secs(30);
    assert_eq!(state.ensure_backoff(later), Duration::from_secs(60));
}

#[test]
fn ensure_backoff_starts_one_when_none_active() {
    let state = RateLimitState::new();
    let now = Instant::now();
    assert_eq!(state.ensure_backoff(now), Duration::from_secs(60));
    assert_eq!(state.reserve("core", now), Duration::from_secs(60));
    let later = now + Duration::from_secs(60);
    assert_eq!(state.ensure_backoff(later), Duration::from_secs(120));
}
