//! Head jobsets of GitLab merge requests and Gitea pull requests.
//!
//! Forge jobsets live in `GitHubJobSets`/`Job` like GitHub's; the
//! `ForgeJobSetTarget` row of a change-request head's jobset names the
//! forge (and, for GitLab, the project) it reports to. The auto-merge
//! gates resolve a change request's head jobsets through that row, joined
//! on the head SHA the MR/PR row records.

use std::collections::BTreeSet;

use anyhow::Result;
use sqlx::{Pool, Sqlite};

use crate::forge::ForgeTarget;
use crate::github::JobDifference;

/// Head jobsets (one per configured job) of a GitLab merge request.
pub async fn gitlab_mr_head_jobsets(
    domain: &str,
    project_id: i64,
    mr_iid: i64,
    pool: &Pool<Sqlite>,
) -> Result<Vec<i64>> {
    let forge = ForgeTarget::GitLab {
        domain: domain.to_string(),
        project_id,
    };
    let jobsets = sqlx::query_scalar(
        "SELECT j.ROWID FROM GitLabMergeRequests mr
         JOIN GitHubJobSets j ON j.sha = mr.head_sha
         JOIN ForgeJobSetTarget t ON t.jobset = j.ROWID
         WHERE mr.domain = ? AND mr.project_id = ? AND mr.mr_iid = ? AND t.forge = ?",
    )
    .bind(domain)
    .bind(project_id)
    .bind(mr_iid)
    .bind(serde_json::to_string(&forge)?)
    .fetch_all(pool)
    .await?;
    Ok(jobsets)
}

/// Head jobsets (one per configured job) of a Gitea pull request.
pub async fn gitea_pr_head_jobsets(
    domain: &str,
    owner: &str,
    repo_name: &str,
    pr_number: i64,
    pool: &Pool<Sqlite>,
) -> Result<Vec<i64>> {
    let forge = ForgeTarget::Gitea {
        domain: domain.to_string(),
    };
    let jobsets = sqlx::query_scalar(
        "SELECT j.ROWID FROM GiteaPullRequests pr
         JOIN GitHubJobSets j
           ON j.sha = pr.head_sha AND j.owner = pr.owner AND j.repo_name = pr.repo_name
         JOIN ForgeJobSetTarget t ON t.jobset = j.ROWID
         WHERE pr.domain = ? AND pr.owner = ? AND pr.repo_name = ? AND pr.pr_number = ?
           AND t.forge = ?",
    )
    .bind(domain)
    .bind(owner)
    .bind(repo_name)
    .bind(pr_number)
    .bind(serde_json::to_string(&forge)?)
    .fetch_all(pool)
    .await?;
    Ok(jobsets)
}

/// Whether the head was evaluated and every head jobset concluded with no
/// new or changed package failing.
pub async fn head_build_succeeded(jobsets: &[i64], pool: &Pool<Sqlite>) -> Result<bool> {
    if jobsets.is_empty() {
        return Ok(false);
    }
    for &jobset_id in jobsets {
        if !crate::db::github::all_jobs_concluded(jobset_id, pool).await?
            || crate::db::github::jobset_has_new_or_changed_failures(jobset_id, pool).await?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Attribute paths of the new or changed packages the head jobsets build
/// (jobs skipped by the rebuild strategy are left out), sorted.
pub async fn head_changed_packages(jobsets: &[i64], pool: &Pool<Sqlite>) -> Result<Vec<String>> {
    let mut packages = BTreeSet::new();
    for &jobset_id in jobsets {
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT name FROM Job
             WHERE jobset = ? AND skipped = 0 AND difference IN (?, ?)",
        )
        .bind(jobset_id)
        .bind(JobDifference::New)
        .bind(JobDifference::Changed)
        .fetch_all(pool)
        .await?;
        packages.extend(names);
    }
    Ok(packages.into_iter().collect())
}

#[cfg(test)]
#[path = "forge_tests.rs"]
mod tests;
