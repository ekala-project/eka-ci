//! Jobsets of forges that report through commit statuses (GitLab, Gitea).
//!
//! Jobsets of every forge are stored in `GitHubJobSets`/`Job`, so the
//! scheduler, `Job.skipped` filtering and the web UI need no forge
//! awareness. A change-request head's jobset additionally gets a
//! `ForgeJobSetTarget` row naming the forge its build status goes to; the
//! recorder reports the jobset there once all its builds concluded.

use std::sync::Arc;

use anyhow::Result;
use sqlx::{Pool, Sqlite};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::router::JobsetRequest;
use super::{CommitStatus, ForgeSenders, ForgeTarget, ForgeTask};
use crate::db::model::drv_id::DrvId;
use crate::db::{DbService, NewGitHubJobset};
use crate::github::CICheckInfo;
use crate::graph::GraphServiceHandle;
use crate::scheduler::IngressTask;

/// What a forge service needs to record jobsets and queue their builds.
pub struct JobsetDeps<'a> {
    pub db_service: &'a DbService,
    pub graph_handle: &'a GraphServiceHandle,
    pub ingress_sender: Option<&'a mpsc::Sender<IngressTask>>,
}

/// Record an evaluated jobset. For a change-request head, also queue the
/// builds of its new or changed packages and return the build status to
/// post on the head commit.
pub async fn create_forge_jobset(
    deps: &JobsetDeps<'_>,
    ci: &CICheckInfo,
    request: &JobsetRequest,
) -> Result<Option<CommitStatus>> {
    let jobset_id = deps
        .db_service
        .create_github_jobset(&NewGitHubJobset {
            sha: &ci.commit,
            name: &request.name,
            owner: &ci.owner,
            repo_name: &ci.repo_name,
            jobs: &request.jobs,
            config_json: request.config_json.as_deref(),
            base_sha: ci.base_commit.as_deref(),
            selected: request.selected_jobs.as_ref(),
        })
        .await?;
    info!(
        "Created jobset {} for {}/{}@{} (job: {}, forge: {})",
        jobset_id,
        ci.owner,
        ci.repo_name,
        ci.commit,
        request.name,
        ci.forge.domain()
    );
    if ci.base_commit.is_none() {
        return Ok(None);
    }

    let pool = &deps.db_service.pool;
    insert_target(jobset_id, &ci.forge, pool).await?;
    let changed = deps.db_service.get_new_or_changed_jobs(jobset_id).await?;
    if let Some(ingress_sender) = deps.ingress_sender {
        crate::scheduler::dispatch_changed_builds(deps.graph_handle, ingress_sender, &changed)
            .await;
    }
    let status =
        initial_build_status(deps.db_service, jobset_id, &request.name, changed.len()).await?;
    Ok(Some(status))
}

/// `pending` while builds are outstanding; the final result right away
/// when nothing is left to build (no build event will conclude it).
async fn initial_build_status(
    db_service: &DbService,
    jobset_id: i64,
    job: &str,
    to_build: usize,
) -> Result<CommitStatus> {
    let status = if db_service.all_jobs_concluded(jobset_id).await? {
        let has_failures = db_service
            .jobset_has_new_or_changed_failures(jobset_id)
            .await?;
        CommitStatus::build_concluded(job, has_failures)
    } else {
        CommitStatus::build_pending(job, to_build)
    };
    claim_report(jobset_id, &status, &db_service.pool).await?;
    Ok(status)
}

/// After a terminal build event for `drv`: post the build status of every
/// forge jobset it concluded. Those are the jobsets of `drv`'s own jobs
/// (`direct_jobsets`) and, after a failure, the jobsets of the jobs it
/// transitively blocked: those turn `TransitiveFailure` without a build
/// event of their own.
pub async fn report_after_terminal_event(
    db_service: &DbService,
    forges: &ForgeSenders,
    drv: &DrvId,
    direct_jobsets: &[i64],
) {
    if forges.gitlab.is_none() && forges.gitea.is_none() {
        return;
    }
    let mut jobset_ids = direct_jobsets.to_vec();
    match jobsets_blocked_by(drv, &db_service.pool).await {
        Ok(blocked) => jobset_ids.extend(blocked),
        Err(e) => warn!(
            "Failed to find forge jobsets blocked by {}: {e:#}",
            drv.store_path()
        ),
    }
    jobset_ids.sort_unstable();
    jobset_ids.dedup();
    report_concluded_jobsets(db_service, forges, &jobset_ids).await;
}

/// Forge jobsets with a built job that `failed` transitively blocks.
async fn jobsets_blocked_by(failed: &DrvId, pool: &Pool<Sqlite>) -> Result<Vec<i64>> {
    let jobsets = sqlx::query_scalar(
        "SELECT DISTINCT j.jobset FROM TransitiveFailure tf
         JOIN Drv d ON d.drv_path = tf.drv_referrer
         JOIN Job j ON j.drv_id = d.ROWID
         JOIN ForgeJobSetTarget t ON t.jobset = j.jobset
         WHERE tf.failed_drv = ? AND j.skipped = 0",
    )
    .bind(failed)
    .fetch_all(pool)
    .await?;
    Ok(jobsets)
}

/// Post the build status of every concluded forge jobset among
/// `jobset_ids`. Called by the recorder after a terminal build event;
/// failures are logged, never propagated into the recorder.
async fn report_concluded_jobsets(
    db_service: &DbService,
    forges: &ForgeSenders,
    jobset_ids: &[i64],
) {
    if forges.gitlab.is_none() && forges.gitea.is_none() {
        return;
    }
    for &jobset_id in jobset_ids {
        if let Err(e) = report_if_concluded(db_service, forges, jobset_id).await {
            warn!("Failed to report forge status of jobset {jobset_id}: {e:#}");
        }
    }
}

async fn report_if_concluded(
    db_service: &DbService,
    forges: &ForgeSenders,
    jobset_id: i64,
) -> Result<()> {
    let pool = &db_service.pool;
    let Some(target) = get_target(jobset_id, pool).await? else {
        return Ok(());
    };
    if !db_service.all_jobs_concluded(jobset_id).await? {
        return Ok(());
    }
    let has_failures = db_service
        .jobset_has_new_or_changed_failures(jobset_id)
        .await?;
    let status = CommitStatus::build_concluded(&target.job, has_failures);
    if !claim_report(jobset_id, &status, pool).await? {
        return Ok(());
    }
    debug!(
        "Jobset {} concluded ({}); reporting to {}",
        jobset_id,
        status.state.as_str(),
        target.ci.forge.domain()
    );
    let sha = target.ci.commit.clone();
    forges
        .send_forge(&Arc::new(target.ci), ForgeTask::PostStatus { sha, status })
        .await
}

/// Record how many jobs the configuration of the change-request head `ci`
/// declares (see [`crate::db::forge::head_build_succeeded`]).
pub async fn record_head_job_count(
    ci: &CICheckInfo,
    job_count: usize,
    pool: &Pool<Sqlite>,
) -> Result<()> {
    sqlx::query(
        "INSERT OR REPLACE INTO ForgeHeadConfig (forge, owner, repo_name, sha, job_count) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(serde_json::to_string(&ci.forge)?)
    .bind(&ci.owner)
    .bind(&ci.repo_name)
    .bind(&ci.commit)
    .bind(i64::try_from(job_count)?)
    .execute(pool)
    .await?;
    Ok(())
}

/// A forge jobset's target, with the commit it reports on.
struct JobsetTarget {
    ci: CICheckInfo,
    job: String,
}

async fn insert_target(jobset_id: i64, forge: &ForgeTarget, pool: &Pool<Sqlite>) -> Result<()> {
    sqlx::query("INSERT OR REPLACE INTO ForgeJobSetTarget (jobset, forge) VALUES (?, ?)")
        .bind(jobset_id)
        .bind(serde_json::to_string(forge)?)
        .execute(pool)
        .await?;
    Ok(())
}

async fn get_target(jobset_id: i64, pool: &Pool<Sqlite>) -> Result<Option<JobsetTarget>> {
    let row: Option<(String, String, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT t.forge, j.sha, j.job, j.owner, j.repo_name, j.base_sha \
         FROM ForgeJobSetTarget t JOIN GitHubJobSets j ON j.ROWID = t.jobset \
         WHERE t.jobset = ?",
    )
    .bind(jobset_id)
    .fetch_optional(pool)
    .await?;
    let Some((forge, sha, job, owner, repo_name, base_sha)) = row else {
        return Ok(None);
    };
    let ci = CICheckInfo {
        commit: sha,
        base_commit: base_sha,
        owner,
        repo_name,
        branch: None,
        forge: serde_json::from_str(&forge)?,
    };
    Ok(Some(JobsetTarget { ci, job }))
}

/// Record `status` as the jobset's reported build state. Returns `false`
/// when that state was already reported, so each outcome is posted once.
async fn claim_report(jobset_id: i64, status: &CommitStatus, pool: &Pool<Sqlite>) -> Result<bool> {
    let state = status.state.as_str();
    let result = sqlx::query(
        "UPDATE ForgeJobSetTarget SET reported_state = ? \
         WHERE jobset = ? AND reported_state IS NOT ?",
    )
    .bind(state)
    .bind(jobset_id)
    .bind(state)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::StatusState;

    async fn jobset(db: &DbService, sha: &str, base: Option<&str>) -> i64 {
        db.create_github_jobset(&NewGitHubJobset {
            sha,
            name: "pkgs",
            owner: "org",
            repo_name: "repo",
            jobs: &[],
            config_json: None,
            base_sha: base,
            selected: None,
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn target_round_trips_and_reports_once() {
        let db = DbService::new_in_memory().await.unwrap();
        let id = jobset(&db, "head", Some("base")).await;
        let forge = ForgeTarget::GitLab {
            domain: "gitlab.example.com".into(),
            project_id: 9,
        };
        insert_target(id, &forge, &db.pool).await.unwrap();

        let target = get_target(id, &db.pool).await.unwrap().unwrap();
        assert_eq!(target.job, "pkgs");
        assert_eq!(target.ci.commit, "head");
        assert_eq!(target.ci.base_commit.as_deref(), Some("base"));
        assert_eq!(target.ci.forge, forge);

        let success = CommitStatus::build_concluded("pkgs", false);
        assert!(claim_report(id, &success, &db.pool).await.unwrap());
        assert!(!claim_report(id, &success, &db.pool).await.unwrap());
        let failure = CommitStatus::build_concluded("pkgs", true);
        assert!(claim_report(id, &failure, &db.pool).await.unwrap());
    }

    #[tokio::test]
    async fn empty_head_jobset_reports_success_immediately() {
        let db = DbService::new_in_memory().await.unwrap();
        let id = jobset(&db, "head", None).await;
        insert_target(id, &ForgeTarget::default(), &db.pool)
            .await
            .unwrap();
        let status = initial_build_status(&db, id, "pkgs", 0).await.unwrap();
        assert_eq!(status.state, StatusState::Success);
        assert_eq!(status.context, "ekaci/build/pkgs");
    }

    fn eval_drv(attr: &str, hash_char: char) -> crate::nix::NixEvalDrv {
        let drv_path = format!("/nix/store/{}-{attr}.drv", hash_char.to_string().repeat(32));
        crate::nix::NixEvalDrv {
            attr: attr.to_string(),
            attr_path: vec![attr.to_string()],
            drv_path,
            input_drvs: Default::default(),
            name: attr.to_string(),
            outputs: Default::default(),
            system: "x86_64-linux".to_string(),
            meta: None,
            pos: None,
        }
    }

    #[tokio::test]
    async fn jobset_concluded_by_transitive_failure_is_posted() {
        use std::str::FromStr;

        use crate::db::model::build_event::{DrvBuildResult, DrvBuildState};

        let db = DbService::new_in_memory().await.unwrap();
        let (dep, pkg) = (eval_drv("dep", 'a'), eval_drv("pkg", 'b'));
        let id = db
            .create_github_jobset(&NewGitHubJobset {
                sha: "head",
                name: "pkgs",
                owner: "org",
                repo_name: "repo",
                jobs: &[dep.clone(), pkg.clone()],
                config_json: None,
                base_sha: Some("base"),
                selected: None,
            })
            .await
            .unwrap();
        let forge = ForgeTarget::Gitea {
            domain: "git.example.org".into(),
        };
        insert_target(id, &forge, &db.pool).await.unwrap();
        let dep_id = DrvId::from_str(&dep.drv_path).unwrap();
        let failure = DrvBuildState::Completed(DrvBuildResult::Failure);
        db.update_drv_status(&dep_id, &failure).await.unwrap();
        let pkg_id = DrvId::from_str(&pkg.drv_path).unwrap();
        db.insert_transitive_failures(&dep_id, &[pkg_id])
            .await
            .unwrap();

        let (tx, mut rx) = mpsc::channel(4);
        let forges = ForgeSenders {
            gitea: Some(tx),
            ..ForgeSenders::default()
        };
        // No direct jobsets: only the blocked job leads to the jobset.
        report_after_terminal_event(&db, &forges, &dep_id, &[]).await;
        drop(forges);

        let Some(crate::gitea::GiteaTask::Forge { task, .. }) = rx.recv().await else {
            panic!("expected a status for the jobset concluded by the failure");
        };
        let ForgeTask::PostStatus { status, .. } = task else {
            panic!("expected PostStatus");
        };
        assert_eq!(status.state, StatusState::Failure);
    }

    #[tokio::test]
    async fn concluded_jobset_is_posted_to_its_forge() {
        let db = DbService::new_in_memory().await.unwrap();
        let id = jobset(&db, "head", Some("base")).await;
        let forge = ForgeTarget::Gitea {
            domain: "git.example.org".into(),
        };
        insert_target(id, &forge, &db.pool).await.unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let forges = ForgeSenders {
            gitea: Some(tx),
            ..ForgeSenders::default()
        };

        report_concluded_jobsets(&db, &forges, &[id, id]).await;
        drop(forges);

        let Some(crate::gitea::GiteaTask::Forge { ci_info, task }) = rx.recv().await else {
            panic!("expected a status for the concluded jobset");
        };
        assert_eq!(ci_info.forge, forge);
        let ForgeTask::PostStatus { sha, status } = task else {
            panic!("expected PostStatus");
        };
        assert_eq!(sha, "head");
        assert_eq!(status.state, StatusState::Success);
        assert!(rx.recv().await.is_none(), "reported once");
    }
}
