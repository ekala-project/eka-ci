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

-- Number of jobs a change-request head's configuration declares, recorded
-- when its configure step completes. The merge gate requires that many
-- head jobsets: a job still evaluating, or whose evaluation failed, has
-- none yet, and must not let the head count as built.
CREATE TABLE IF NOT EXISTS ForgeHeadConfig (
    -- JSON-encoded ForgeTarget, as in ForgeJobSetTarget
    forge TEXT NOT NULL,
    owner TEXT NOT NULL,
    repo_name TEXT NOT NULL,
    sha TEXT NOT NULL,
    job_count INTEGER NOT NULL,
    PRIMARY KEY (forge, owner, repo_name, sha)
);
