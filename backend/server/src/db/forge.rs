//! Head jobsets of GitLab merge requests and Gitea pull requests.
//!
//! Forge jobsets live in `GitHubJobSets`/`Job` like GitHub's; the
//! `ForgeJobSetTarget` row of a change-request head's jobset names the
//! forge (and, for GitLab, the project) it reports to. The auto-merge
//! gates resolve a change request's head jobsets through that row, joined
//! on the head SHA the MR/PR row records, and compare them with the job
//! count the head's configuration declared (`ForgeHeadConfig`).

use std::collections::BTreeSet;

use anyhow::Result;
use sqlx::{Pool, Sqlite};

use crate::forge::ForgeTarget;
use crate::github::JobDifference;

/// The jobsets evaluated so far for a change request's head, and how many
/// jobs its configuration declares (`None` until configured).
#[derive(Debug, Default)]
pub struct HeadJobsets {
    pub jobsets: Vec<i64>,
    pub expected: Option<i64>,
}

/// Head jobsets (one per configured job) of a GitLab merge request.
pub async fn gitlab_mr_head_jobsets(
    domain: &str,
    project_id: i64,
    mr_iid: i64,
    pool: &Pool<Sqlite>,
) -> Result<HeadJobsets> {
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
    // The project id in `forge` identifies the repository.
    let expected = sqlx::query_scalar(
        "SELECT c.job_count FROM GitLabMergeRequests mr
         JOIN ForgeHeadConfig c ON c.sha = mr.head_sha
         WHERE mr.domain = ? AND mr.project_id = ? AND mr.mr_iid = ? AND c.forge = ?",
    )
    .bind(domain)
    .bind(project_id)
    .bind(mr_iid)
    .bind(serde_json::to_string(&forge)?)
    .fetch_optional(pool)
    .await?;
    Ok(HeadJobsets { jobsets, expected })
}

/// Head jobsets (one per configured job) of a Gitea pull request.
pub async fn gitea_pr_head_jobsets(
    domain: &str,
    owner: &str,
    repo_name: &str,
    pr_number: i64,
    pool: &Pool<Sqlite>,
) -> Result<HeadJobsets> {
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
    let expected = sqlx::query_scalar(
        "SELECT c.job_count FROM GiteaPullRequests pr
         JOIN ForgeHeadConfig c
           ON c.sha = pr.head_sha AND c.owner = pr.owner AND c.repo_name = pr.repo_name
         WHERE pr.domain = ? AND pr.owner = ? AND pr.repo_name = ? AND pr.pr_number = ?
           AND c.forge = ?",
    )
    .bind(domain)
    .bind(owner)
    .bind(repo_name)
    .bind(pr_number)
    .bind(serde_json::to_string(&forge)?)
    .fetch_optional(pool)
    .await?;
    Ok(HeadJobsets { jobsets, expected })
}

/// Whether the head was configured, every configured job was evaluated
/// into a jobset, and every head jobset concluded with no new or changed
/// package failing. A job still evaluating, or whose evaluation failed,
/// has no jobset, so the head is not built.
pub async fn head_build_succeeded(head: &HeadJobsets, pool: &Pool<Sqlite>) -> Result<bool> {
    let Some(expected) = head.expected else {
        return Ok(false);
    };
    let evaluated = i64::try_from(head.jobsets.len())?;
    if head.jobsets.is_empty() || evaluated < expected {
        return Ok(false);
    }
    for &jobset_id in &head.jobsets {
        if !crate::db::github::all_jobs_concluded(jobset_id, pool).await?
            || crate::db::github::jobset_has_new_or_changed_failures(jobset_id, pool).await?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Attribute paths of the new or changed packages of the head jobsets,
/// sorted. Jobs skipped by the rebuild strategy are included: they still
/// change, so their maintainers must authorize the merge (as on GitHub).
pub async fn head_changed_packages(jobsets: &[i64], pool: &Pool<Sqlite>) -> Result<Vec<String>> {
    let mut packages = BTreeSet::new();
    for &jobset_id in jobsets {
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT name FROM Job
             WHERE jobset = ? AND difference IN (?, ?)",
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
