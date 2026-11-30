-- Migration: Remove the unused Blocked build state
-- Created: 2026-11-30
-- Purpose: DrvBuildState::Blocked (encoded as 100) was never assigned by any
-- code path; non-retryable interruptions propagate TransitiveFailure instead.
-- The variant has been removed, so a stray 100 would no longer decode. No
-- row should hold it, but reset any that do to Queued (0) so the scheduler
-- re-evaluates them on startup like any other non-terminal drv.
UPDATE Drv SET build_state = 0 WHERE build_state = 100;
UPDATE DrvBuildEvent SET state = 0 WHERE state = 100;
