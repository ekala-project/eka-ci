//! GitHub API rate-limit tracking.
//!
//! Every response from the GitHub App client passes through
//! [`RateLimitLayer`], which feeds its rate-limit headers into a shared
//! [`RateLimitState`]. Before each request the layer asks the state how
//! long to wait:
//!
//! - after a 429, or a 403 carrying `retry-after` / `x-ratelimit-remaining: 0`,
//!   all requests are held until `retry-after` or the window reset
//!   (bounded by [`policy::MAX_BACKOFF`]);
//! - when a response reports the budget exhausted, the same block applies
//!   before the next request is even sent;
//! - when less than 10% of a budget (`core`, `graphql`, ...) is left,
//!   requests against it are spaced to spread the remainder over the
//!   window.
//!
//! Each GitHub App has its own state, shared by its app client and every
//! installation client derived from it: GitHub's limits are per app and
//! installation, and its secondary limits span REST and GraphQL.

mod layer;
pub(crate) mod policy;

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http::StatusCode;
use tracing::{info, warn};

pub(crate) use layer::RateLimitLayer;
pub(crate) use policy::RateLimitHeaders;

/// Budget used for requests whose response did not name one.
const DEFAULT_RESOURCE: &str = "core";

/// Shared view of GitHub's rate limits, updated from response headers.
#[derive(Default)]
pub(crate) struct RateLimitState {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// No request may be sent before this instant.
    blocked_until: Option<Instant>,
    /// Rate-limit rejections in a row (reset by any 2xx response).
    consecutive_limited: u32,
    /// When the last 403 or 429 response arrived.
    last_rejected: Option<Instant>,
    /// Per-budget pacing, present only while that budget is low.
    pacing: HashMap<String, Pacing>,
}

struct Pacing {
    interval: Duration,
    next_slot: Instant,
}

impl Inner {
    fn block_for(&mut self, now: Instant, wait: Duration) {
        let until = now + wait;
        if self.blocked_until.is_none_or(|b| b < until) {
            self.blocked_until = Some(until);
        }
    }

    fn set_pacing(&mut self, resource: &str, interval: Duration, now: Instant) {
        if interval.is_zero() {
            self.pacing.remove(resource);
            return;
        }
        let entry = self.pacing.entry(resource.to_owned()).or_insert(Pacing {
            interval,
            next_slot: now,
        });
        entry.interval = interval;
    }
}

impl RateLimitState {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reserve a send slot for a request against `resource` and return
    /// how long the caller must wait before sending it.
    pub(crate) fn reserve(&self, resource: &str, now: Instant) -> Duration {
        let mut inner = self.lock();
        let mut start = now;
        match inner.blocked_until {
            Some(until) if until > now => start = until,
            Some(_) => inner.blocked_until = None,
            None => {},
        }
        if let Some(pacing) = inner.pacing.get_mut(resource) {
            let slot = start.max(pacing.next_slot);
            pacing.next_slot = slot + pacing.interval;
            start = slot;
        }
        start - now
    }

    /// Record one response's status and rate-limit headers.
    pub(crate) fn observe(
        &self,
        status: StatusCode,
        headers: &RateLimitHeaders,
        now: Instant,
        now_epoch: u64,
    ) {
        let mut inner = self.lock();
        if status == StatusCode::FORBIDDEN || status == StatusCode::TOO_MANY_REQUESTS {
            inner.last_rejected = Some(now);
        }
        if policy::is_rate_limited(status, headers) {
            let wait = policy::limited_backoff(headers, now_epoch, inner.consecutive_limited);
            inner.consecutive_limited = inner.consecutive_limited.saturating_add(1);
            inner.block_for(now, wait);
            warn!(%status, ?wait, ?headers, "GitHub API rate limit hit, pausing requests");
            return;
        }
        if status.is_success() {
            inner.consecutive_limited = 0;
        }
        if let Some(wait) = policy::exhausted_wait(headers, now_epoch) {
            info!(?wait, "GitHub API budget exhausted, pausing until reset");
            inner.block_for(now, wait);
        }
        let resource = headers.resource.as_deref().unwrap_or(DEFAULT_RESOURCE);
        let interval = policy::pace_interval(headers, now_epoch);
        inner.set_pacing(resource, interval, now);
    }

    /// When this client last received a 403 or 429 response.
    pub(crate) fn last_rejected(&self) -> Option<Instant> {
        self.lock().last_rejected
    }

    /// Ensure a backoff is in effect after a rate-limit error. Used when
    /// the error was recognised from its message (a secondary-limit 403
    /// without timing headers), which the layer could not classify.
    /// Returns the remaining wait.
    pub(crate) fn ensure_backoff(&self, now: Instant) -> Duration {
        let mut inner = self.lock();
        if let Some(until) = inner.blocked_until.filter(|u| *u > now) {
            return until - now;
        }
        let wait = policy::exponential_backoff(inner.consecutive_limited);
        inner.consecutive_limited = inner.consecutive_limited.saturating_add(1);
        inner.block_for(now, wait);
        warn!(
            ?wait,
            "GitHub API secondary rate limit hit, pausing requests"
        );
        wait
    }
}

/// Current UTC time in epoch seconds (0 if the clock is before 1970).
pub(crate) fn epoch_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
