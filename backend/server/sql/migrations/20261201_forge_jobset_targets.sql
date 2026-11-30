-- Jobsets evaluated for a GitLab merge request or Gitea pull request.
--
-- Jobsets of every forge live in GitHubJobSets/Job so the scheduler,
-- gating and the web UI treat them alike. This table records which forge
-- a change-request head's jobset reports to, and the last build status
-- posted for it so a concluded jobset is reported once per outcome.
CREATE TABLE IF NOT EXISTS ForgeJobSetTarget (
    jobset INTEGER PRIMARY KEY,
    -- JSON-encoded ForgeTarget, e.g. {"kind":"gitlab","domain":"…","project_id":1}
    forge TEXT NOT NULL,
    -- Last `ekaci/build/{job}` state posted ("pending", "success", "failure")
    reported_state TEXT,
    FOREIGN KEY (jobset) REFERENCES GitHubJobSets(ROWID) ON DELETE CASCADE
);
