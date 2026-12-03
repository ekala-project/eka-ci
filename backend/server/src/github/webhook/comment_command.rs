//! `@eka-ci` comment commands on GitHub PRs.
//!
//! The parser is shared by every forge and lives in
//! [`crate::forge::comment_command`]; this module re-exports it and adds
//! the GitHub-specific per-user rate limit.

pub use crate::forge::comment_command::{CommentCommand, parse_comment_command};

// ---------------------------------------------------------------------
// Per-(user, owner, repo) rate limit. Protects the installation's
// shared 5000 req/hr API budget from comment-driven amplification.
// Rejections are silent — feedback would itself amplify spam.
// State is process-local; restarts clear it.
// ---------------------------------------------------------------------

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Minimum interval between accepted commands per `(user_id, owner, repo)`.
pub(crate) const COMMAND_MIN_INTERVAL: Duration = Duration::from_secs(5);

/// Map size cap. On overflow, entries older than `2 * COMMAND_MIN_INTERVAL`
/// are pruned opportunistically on insert. 10k entries ≈ <1 MB.
const RATE_LIMIT_MAP_MAX_ENTRIES: usize = 10_000;

type RateLimitKey = (i64, String, String);

static COMMAND_RATE_LIMITS: LazyLock<Mutex<HashMap<RateLimitKey, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Accept-and-record a command from `(user_id, owner, repo)`. Returns
/// `true` to accept, `false` to rate-limit. Fail-open on lock poison.
pub(crate) fn check_and_record_rate_limit(user_id: i64, owner: &str, repo: &str) -> bool {
    check_and_record_rate_limit_inner(
        &COMMAND_RATE_LIMITS,
        user_id,
        owner,
        repo,
        Instant::now(),
        COMMAND_MIN_INTERVAL,
    )
}

/// Pure core; tests pass synthetic map + `Instant` to avoid sleeps.
fn check_and_record_rate_limit_inner(
    map: &Mutex<HashMap<RateLimitKey, Instant>>,
    user_id: i64,
    owner: &str,
    repo: &str,
    now: Instant,
    min_interval: Duration,
) -> bool {
    let mut map = match map.lock() {
        Ok(g) => g,
        Err(_) => return true, // fail-open on poison
    };
    let key = (user_id, owner.to_string(), repo.to_string());

    if let Some(&last) = map.get(&key) {
        if now.saturating_duration_since(last) < min_interval {
            return false;
        }
    }

    map.insert(key, now);

    // Opportunistic prune on insert once the map is over the cap.
    if map.len() > RATE_LIMIT_MAP_MAX_ENTRIES {
        if let Some(cutoff) = now.checked_sub(min_interval * 2) {
            map.retain(|_, ts| *ts > cutoff);
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------
    // Rate limiter tests. These exercise `check_and_record_rate_limit_inner`
    // with a caller-supplied map and synthetic `Instant`s so we can test
    // interval semantics deterministically without sleeps.
    // -----------------------------------------------------------------

    fn fresh_map() -> Mutex<HashMap<RateLimitKey, Instant>> {
        Mutex::new(HashMap::new())
    }

    #[test]
    fn rate_limit_accepts_first_request() {
        let map = fresh_map();
        let t0 = Instant::now();
        let accepted = check_and_record_rate_limit_inner(
            &map,
            42,
            "acme",
            "widgets",
            t0,
            Duration::from_secs(5),
        );
        assert!(accepted, "first request from a new key should be accepted");
        assert_eq!(map.lock().unwrap().len(), 1);
    }

    #[test]
    fn rate_limit_rejects_immediate_retry() {
        let map = fresh_map();
        let t0 = Instant::now();
        let min = Duration::from_secs(5);

        assert!(check_and_record_rate_limit_inner(
            &map, 42, "a", "r", t0, min
        ));
        // Second call 1s later is well inside the 5s window.
        let t1 = t0 + Duration::from_secs(1);
        assert!(
            !check_and_record_rate_limit_inner(&map, 42, "a", "r", t1, min),
            "second request inside the interval should be rejected"
        );
    }

    #[test]
    fn rate_limit_accepts_after_interval_elapses() {
        let map = fresh_map();
        let t0 = Instant::now();
        let min = Duration::from_secs(5);

        assert!(check_and_record_rate_limit_inner(
            &map, 42, "a", "r", t0, min
        ));
        // Just past the interval boundary.
        let t1 = t0 + Duration::from_secs(5) + Duration::from_millis(1);
        assert!(
            check_and_record_rate_limit_inner(&map, 42, "a", "r", t1, min),
            "request after the interval should be accepted"
        );
    }

    #[test]
    fn rate_limit_keys_differ_by_user() {
        let map = fresh_map();
        let t0 = Instant::now();
        let min = Duration::from_secs(5);

        assert!(check_and_record_rate_limit_inner(
            &map, 42, "a", "r", t0, min
        ));
        // Different user at same instant must not inherit user 42's limit.
        assert!(
            check_and_record_rate_limit_inner(&map, 43, "a", "r", t0, min),
            "different user should have an independent bucket"
        );
    }

    #[test]
    fn rate_limit_keys_differ_by_repo() {
        let map = fresh_map();
        let t0 = Instant::now();
        let min = Duration::from_secs(5);

        assert!(check_and_record_rate_limit_inner(
            &map, 42, "a", "r1", t0, min
        ));
        assert!(
            check_and_record_rate_limit_inner(&map, 42, "a", "r2", t0, min),
            "same user on a different repo should have an independent bucket"
        );
        assert!(
            check_and_record_rate_limit_inner(&map, 42, "b", "r1", t0, min),
            "same user on a different owner should have an independent bucket"
        );
    }

    #[test]
    fn rate_limit_prunes_when_oversized() {
        // Verify opportunistic pruning fires on insert once the map
        // exceeds `RATE_LIMIT_MAP_MAX_ENTRIES`. Construct a map just
        // over the threshold with stale timestamps, then trigger a
        // fresh insert with `now` well past `2 * min_interval` so the
        // retain pass drops everything old.
        let map = fresh_map();
        let min = Duration::from_secs(5);
        let stale = Instant::now();

        {
            let mut g = map.lock().unwrap();
            for i in 0..=RATE_LIMIT_MAP_MAX_ENTRIES as i64 {
                g.insert((i, "a".into(), "r".into()), stale);
            }
        }

        // Now insert a new entry well past 2 * min_interval from the
        // stale timestamps. The prune branch keeps only entries newer
        // than `now - 2 * min_interval`, so everything stale should go.
        let now = stale + Duration::from_secs(60);
        assert!(check_and_record_rate_limit_inner(
            &map, 9_999_999, "a", "r", now, min
        ));

        let len = map.lock().unwrap().len();
        // After prune, only the freshly-inserted entry should remain.
        assert_eq!(len, 1, "prune should drop stale entries; got len={}", len);
    }

    #[test]
    fn rate_limit_no_prune_when_within_cap() {
        // Under the cap, pruning must not run even if entries are stale.
        let map = fresh_map();
        let min = Duration::from_secs(5);
        let stale = Instant::now();

        {
            let mut g = map.lock().unwrap();
            // Well under the cap.
            for i in 0..100 {
                g.insert((i, "a".into(), "r".into()), stale);
            }
        }

        let now = stale + Duration::from_secs(60);
        assert!(check_and_record_rate_limit_inner(
            &map, 100_000, "a", "r", now, min
        ));

        // All 100 stale entries plus the new one survive.
        assert_eq!(map.lock().unwrap().len(), 101);
    }
}
