//! How a build result changes a drv's state (the spec's `record_*` and
//! `drop_stale_result` actions).
//!
//! The decision is made against the drv's current in-memory state, under a
//! compare-and-set (see `GraphServiceHandle::transition`), never against
//! its DB row: the DB is written behind and used to lag the state the
//! builder set, so a fast failure could find the drv still `Buildable` and
//! be dropped, leaving the drv `Building` forever.

use shared::types::{DrvBuildResult, DrvBuildState};

/// The state `result` moves a drv in `current` to, spending the retry
/// budget in `failed_attempts` for a failure; `None` if the result is
/// stale and must be ignored.
///
/// * A success applies from any state but `Completed(Success)` (a cache
///   hit may complete a drv that is queued, dispatched or even failed).
/// * A failure or interruption applies only to a `Building` drv: it
///   belongs to a build that is no longer the drv's current one (a cache
///   hit completed it, or it was reset after a restart).
/// * A failure or retryable interruption is retried once: the first moves
///   the drv to `FailedRetry`, the second to `Completed(Failure)`.
pub(super) fn next_state(
    result: &DrvBuildState,
    current: &DrvBuildState,
    failed_attempts: &mut u8,
) -> Option<DrvBuildState> {
    use DrvBuildState::*;
    let building = *current == Building;
    match result {
        Completed(DrvBuildResult::Success) => {
            (*current != Completed(DrvBuildResult::Success)).then(|| result.clone())
        },
        Completed(DrvBuildResult::Failure) => building.then(|| spend_attempt(failed_attempts)),
        Interrupted(kind) if kind.is_retryable() => {
            building.then(|| spend_attempt(failed_attempts))
        },
        Interrupted(_) => building.then(|| result.clone()),
        UnsatisfiableRequirements => (!current.is_terminal()).then(|| result.clone()),
        Queued | Buildable | FailedRetry | Building | TransitiveFailure => None,
    }
}

/// Count a failed attempt: the first is retried, the second is final.
fn spend_attempt(failed_attempts: &mut u8) -> DrvBuildState {
    *failed_attempts = failed_attempts.saturating_add(1);
    if *failed_attempts >= 2 {
        DrvBuildState::Completed(DrvBuildResult::Failure)
    } else {
        DrvBuildState::FailedRetry
    }
}

#[cfg(test)]
mod tests {
    use shared::types::DrvBuildInterruptionKind as Kind;

    use super::*;

    const SUCCESS: DrvBuildState = DrvBuildState::Completed(DrvBuildResult::Success);
    const FAILURE: DrvBuildState = DrvBuildState::Completed(DrvBuildResult::Failure);

    fn apply(
        result: &DrvBuildState,
        current: DrvBuildState,
        attempts: u8,
    ) -> (Option<DrvBuildState>, u8) {
        let mut attempts = attempts;
        let next = next_state(result, &current, &mut attempts);
        (next, attempts)
    }

    #[test]
    fn a_failure_is_retried_once() {
        use DrvBuildState::*;
        assert_eq!(apply(&FAILURE, Building, 0), (Some(FailedRetry), 1));
        // The retry keeps its budget through dispatch (Buildable, Building).
        assert_eq!(apply(&FAILURE, Building, 1), (Some(FAILURE), 2));
    }

    #[test]
    fn a_retryable_interruption_spends_the_same_budget() {
        use DrvBuildState::*;
        let timeout = Interrupted(Kind::Timeout);
        assert_eq!(apply(&timeout, Building, 0), (Some(FailedRetry), 1));
        assert_eq!(apply(&timeout, Building, 1), (Some(FAILURE), 2));
    }

    #[test]
    fn a_failure_of_a_drv_that_is_not_building_is_stale() {
        use DrvBuildState::*;
        for current in [Queued, Buildable, FailedRetry, SUCCESS, TransitiveFailure] {
            assert_eq!(
                apply(&FAILURE, current.clone(), 0),
                (None, 0),
                "{current:?}"
            );
            let timeout = Interrupted(Kind::Timeout);
            assert_eq!(
                apply(&timeout, current.clone(), 0),
                (None, 0),
                "{current:?}"
            );
        }
    }

    #[test]
    fn a_non_retryable_interruption_is_final() {
        let cancelled = DrvBuildState::Interrupted(Kind::Cancelled);
        let next = apply(&cancelled, DrvBuildState::Building, 0);
        assert_eq!(next, (Some(cancelled), 0));
    }

    #[test]
    fn a_success_applies_once_from_any_other_state() {
        use DrvBuildState::*;
        for current in [Queued, Buildable, FailedRetry, Building, FAILURE] {
            assert_eq!(
                apply(&SUCCESS, current.clone(), 0).0,
                Some(SUCCESS),
                "{current:?}"
            );
        }
        assert_eq!(apply(&SUCCESS, SUCCESS, 0).0, None);
    }

    #[test]
    fn unsatisfiable_requirements_never_overwrite_a_terminal_state() {
        use DrvBuildState::*;
        let unsat = UnsatisfiableRequirements;
        assert_eq!(
            apply(&unsat, Buildable, 0).0,
            Some(UnsatisfiableRequirements)
        );
        assert_eq!(apply(&unsat, SUCCESS, 0).0, None);
        assert_eq!(apply(&unsat, UnsatisfiableRequirements, 0).0, None);
    }
}
