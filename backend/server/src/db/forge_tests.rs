use std::str::FromStr;

use sqlx::SqlitePool;

use super::*;
use crate::db::github::{create_jobs_for_jobset, create_jobset};
use crate::db::model::Drv;
use crate::db::model::build_event::{DrvBuildResult, DrvBuildState};
use crate::db::model::drv::insert_drv;
use crate::db::model::drv_id::DrvId;
use crate::db::{gitea, gitlab};
use crate::nix::NixEvalDrv;

const DOMAIN: &str = "git.example.org";
const PROJECT_ID: i64 = 7;
const HEAD: &str = "headsha";

const SUCCESS: DrvBuildState = DrvBuildState::Completed(DrvBuildResult::Success);
const FAILURE: DrvBuildState = DrvBuildState::Completed(DrvBuildResult::Failure);

fn drv_path(hash_char: char, attr: &str) -> String {
    format!("/nix/store/{}-{attr}.drv", hash_char.to_string().repeat(32))
}

fn gitlab_target(project_id: i64) -> ForgeTarget {
    ForgeTarget::GitLab {
        domain: DOMAIN.to_string(),
        project_id,
    }
}

fn gitea_target() -> ForgeTarget {
    ForgeTarget::Gitea {
        domain: DOMAIN.to_string(),
    }
}

async fn add_drv(pool: &SqlitePool, path: &str, state: DrvBuildState) -> anyhow::Result<()> {
    let drv = Drv {
        drv_path: DrvId::from_str(path)?,
        system: "x86_64-linux".to_string(),
        prefer_local_build: false,
        required_system_features: None,
        is_fod: false,
        build_state: state,
        output_size: None,
        closure_size: None,
        pname: None,
        version: None,
        license_json: None,
        maintainers_json: None,
        meta_position: None,
        broken: None,
        insecure: None,
    };
    insert_drv(pool, &drv).await
}

async fn set_state(pool: &SqlitePool, path: &str, state: DrvBuildState) -> anyhow::Result<()> {
    sqlx::query("UPDATE Drv SET build_state = ? WHERE drv_path = ?")
        .bind(state)
        .bind(DrvId::from_str(path)?)
        .execute(pool)
        .await?;
    Ok(())
}

/// A head jobset of `job` with one (new) package `attr` in `state`,
/// reporting to `forge` when given — as `create_forge_jobset` records it.
async fn head_jobset(
    pool: &SqlitePool,
    job: &str,
    attr: (&str, char, DrvBuildState),
    forge: Option<&ForgeTarget>,
) -> anyhow::Result<i64> {
    let (name, hash_char, state) = attr;
    let path = drv_path(hash_char, name);
    add_drv(pool, &path, DrvBuildState::Queued).await?;
    let jobset_id = create_jobset(HEAD, job, "org", "repo", None, pool).await?;
    let eval_drv = NixEvalDrv {
        attr: name.to_string(),
        attr_path: vec![name.to_string()],
        drv_path: path.clone(),
        input_drvs: Default::default(),
        name: name.to_string(),
        outputs: Default::default(),
        system: "x86_64-linux".to_string(),
        meta: None,
        pos: None,
    };
    create_jobs_for_jobset(jobset_id, &[eval_drv], None, pool).await?;
    set_state(pool, &path, state).await?;
    if let Some(forge) = forge {
        sqlx::query("INSERT INTO ForgeJobSetTarget (jobset, forge) VALUES (?, ?)")
            .bind(jobset_id)
            .bind(serde_json::to_string(forge)?)
            .execute(pool)
            .await?;
    }
    Ok(jobset_id)
}

/// Record that the head's configuration declares `job_count` jobs, as the
/// forge services do once the configure step completes.
async fn configure(pool: &SqlitePool, forge: &ForgeTarget, job_count: usize) -> anyhow::Result<()> {
    let ci = crate::github::CICheckInfo {
        commit: HEAD.to_string(),
        base_commit: Some("basesha".to_string()),
        owner: "org".to_string(),
        repo_name: "repo".to_string(),
        branch: None,
        forge: forge.clone(),
    };
    crate::forge::jobset::record_head_job_count(&ci, job_count, pool).await
}

async fn insert_mr(pool: &SqlitePool) -> anyhow::Result<()> {
    gitlab::upsert_merge_request(
        1, "org", "repo", PROJECT_ID, DOMAIN, HEAD, "main", "MR", "alice", "opened", pool,
    )
    .await
}

async fn insert_pr(pool: &SqlitePool) -> anyhow::Result<()> {
    gitea::upsert_pull_request(
        1, "org", "repo", DOMAIN, HEAD, "basesha", "PR", "alice", "open", pool,
    )
    .await
}

async fn mr_succeeded(pool: &SqlitePool) -> anyhow::Result<bool> {
    gitlab::mr_head_build_succeeded(DOMAIN, PROJECT_ID, 1, pool).await
}

async fn pr_succeeded(pool: &SqlitePool) -> anyhow::Result<bool> {
    gitea::pr_head_build_succeeded(DOMAIN, "org", "repo", 1, pool).await
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn gitlab_mr_without_head_jobset_is_not_built(pool: SqlitePool) -> anyhow::Result<()> {
    insert_mr(&pool).await?;
    assert!(!mr_succeeded(&pool).await?);
    assert!(
        gitlab::get_mr_changed_packages(DOMAIN, PROJECT_ID, 1, &pool)
            .await?
            .is_empty()
    );
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn gitlab_mr_head_build_succeeds_once_all_jobs_built(pool: SqlitePool) -> anyhow::Result<()> {
    insert_mr(&pool).await?;
    let target = gitlab_target(PROJECT_ID);
    configure(&pool, &target, 2).await?;
    head_jobset(&pool, "pkgs", ("hello", 'a', SUCCESS), Some(&target)).await?;
    let pending = drv_path('b', "world");
    head_jobset(
        &pool,
        "more",
        ("world", 'b', DrvBuildState::Building),
        Some(&target),
    )
    .await?;
    assert!(!mr_succeeded(&pool).await?, "a job is still building");

    set_state(&pool, &pending, SUCCESS).await?;
    assert!(mr_succeeded(&pool).await?);
    let changed = gitlab::get_mr_changed_packages(DOMAIN, PROJECT_ID, 1, &pool).await?;
    assert_eq!(changed, ["hello", "world"]);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn gitlab_mr_needs_a_jobset_for_every_configured_job(pool: SqlitePool) -> anyhow::Result<()> {
    insert_mr(&pool).await?;
    let target = gitlab_target(PROJECT_ID);
    head_jobset(&pool, "pkgs", ("hello", 'a', SUCCESS), Some(&target)).await?;
    assert!(
        !mr_succeeded(&pool).await?,
        "the configure step has not completed"
    );

    // A second job is still evaluating (or failed to evaluate).
    configure(&pool, &target, 2).await?;
    assert!(
        !mr_succeeded(&pool).await?,
        "only one of two jobs evaluated"
    );

    head_jobset(&pool, "more", ("world", 'b', SUCCESS), Some(&target)).await?;
    assert!(mr_succeeded(&pool).await?);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn gitlab_mr_head_build_failure_is_not_success(pool: SqlitePool) -> anyhow::Result<()> {
    insert_mr(&pool).await?;
    let target = gitlab_target(PROJECT_ID);
    configure(&pool, &target, 1).await?;
    head_jobset(&pool, "pkgs", ("hello", 'a', FAILURE), Some(&target)).await?;
    assert!(!mr_succeeded(&pool).await?);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn gitlab_mr_ignores_jobsets_of_other_targets(pool: SqlitePool) -> anyhow::Result<()> {
    insert_mr(&pool).await?;
    // Same SHA, but evaluated for another project, and as a base (no target).
    configure(&pool, &gitlab_target(PROJECT_ID), 1).await?;
    let other = gitlab_target(PROJECT_ID + 1);
    head_jobset(&pool, "pkgs", ("hello", 'a', SUCCESS), Some(&other)).await?;
    head_jobset(&pool, "base", ("world", 'b', SUCCESS), None).await?;
    assert!(!mr_succeeded(&pool).await?);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn gitea_pr_without_head_jobset_is_not_built(pool: SqlitePool) -> anyhow::Result<()> {
    insert_pr(&pool).await?;
    assert!(!pr_succeeded(&pool).await?);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn gitea_pr_head_build_succeeds_once_all_jobs_built(pool: SqlitePool) -> anyhow::Result<()> {
    insert_pr(&pool).await?;
    configure(&pool, &gitea_target(), 1).await?;
    let path = drv_path('a', "hello");
    let state = DrvBuildState::Queued;
    head_jobset(&pool, "pkgs", ("hello", 'a', state), Some(&gitea_target())).await?;
    assert!(!pr_succeeded(&pool).await?, "the job is still queued");

    set_state(&pool, &path, SUCCESS).await?;
    assert!(pr_succeeded(&pool).await?);
    let changed = gitea::get_pr_changed_packages(DOMAIN, "org", "repo", 1, &pool).await?;
    assert_eq!(changed, ["hello"]);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn gitea_pr_head_build_failure_is_not_success(pool: SqlitePool) -> anyhow::Result<()> {
    insert_pr(&pool).await?;
    configure(&pool, &gitea_target(), 1).await?;
    head_jobset(
        &pool,
        "pkgs",
        ("hello", 'a', FAILURE),
        Some(&gitea_target()),
    )
    .await?;
    assert!(!pr_succeeded(&pool).await?);
    Ok(())
}

#[sqlx::test(migrations = "./sql/migrations")]
async fn gitea_pr_ignores_jobsets_of_other_forges(pool: SqlitePool) -> anyhow::Result<()> {
    insert_pr(&pool).await?;
    configure(&pool, &gitea_target(), 1).await?;
    let gitlab = gitlab_target(PROJECT_ID);
    head_jobset(&pool, "pkgs", ("hello", 'a', SUCCESS), Some(&gitlab)).await?;
    assert!(!pr_succeeded(&pool).await?);
    Ok(())
}
