//! Lookups for the drvs a failure blocked, so the recorder can report them
//! like the failed drv itself (they turn `TransitiveFailure` without a build
//! event of their own).

use sqlx::{Pool, QueryBuilder, Sqlite};

use crate::db::model::DrvId;

/// Drvs per query, well below SQLite's bound-parameter limit.
const CHUNK: usize = 500;

/// The jobsets with a (non-skipped) job whose drv is one of `drvs`.
pub async fn jobsets_of_drvs(drvs: &[DrvId], pool: &Pool<Sqlite>) -> anyhow::Result<Vec<i64>> {
    let mut jobsets = Vec::new();
    for chunk in drvs.chunks(CHUNK) {
        let mut query = QueryBuilder::<Sqlite>::new(
            "SELECT DISTINCT j.jobset FROM Job j JOIN Drv d ON d.ROWID = j.drv_id \
             WHERE j.skipped = 0 AND d.drv_path IN (",
        );
        let mut separated = query.separated(", ");
        for drv in chunk {
            separated.push_bind(drv);
        }
        query.push(")");
        jobsets.extend(query.build_query_scalar::<i64>().fetch_all(pool).await?);
    }
    jobsets.sort_unstable();
    jobsets.dedup();
    Ok(jobsets)
}

/// The drvs among `drvs` that have a GitHub check run.
pub async fn drvs_with_check_runs(
    drvs: &[DrvId],
    pool: &Pool<Sqlite>,
) -> anyhow::Result<Vec<DrvId>> {
    let mut found = Vec::new();
    for chunk in drvs.chunks(CHUNK) {
        let mut query = QueryBuilder::<Sqlite>::new(
            "SELECT DISTINCT drv_path FROM CheckRun WHERE drv_path IN (",
        );
        let mut separated = query.separated(", ");
        for drv in chunk {
            separated.push_bind(drv);
        }
        query.push(")");
        found.extend(query.build_query_scalar::<DrvId>().fetch_all(pool).await?);
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;
    use crate::db::DbService;
    use crate::db::github::{create_jobs_for_jobset, create_jobset, insert_check_run_info};
    use crate::db::model::Drv;
    use crate::db::model::build_event::DrvBuildState;
    use crate::db::model::drv::insert_drv;
    use crate::nix::NixEvalDrv;

    fn path(c: char, name: &str) -> String {
        format!("/nix/store/{}-{name}.drv", c.to_string().repeat(32))
    }

    async fn add_drv(pool: &Pool<Sqlite>, path: &str) -> DrvId {
        let id = DrvId::from_str(path).unwrap();
        let drv = Drv {
            drv_path: id.clone(),
            system: "x86_64-linux".into(),
            prefer_local_build: false,
            required_system_features: None,
            is_fod: false,
            build_state: DrvBuildState::TransitiveFailure,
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
        insert_drv(pool, &drv).await.unwrap();
        id
    }

    async fn add_job(pool: &Pool<Sqlite>, sha: &str, name: &str, drv_path: &str) -> i64 {
        let jobset = create_jobset(sha, "job", "org", "repo", None, pool)
            .await
            .unwrap();
        let eval_drv = NixEvalDrv {
            attr: name.into(),
            attr_path: vec![name.into()],
            drv_path: drv_path.into(),
            input_drvs: Default::default(),
            name: name.into(),
            outputs: Default::default(),
            system: "x86_64-linux".into(),
            meta: None,
            pos: None,
        };
        create_jobs_for_jobset(jobset, &[eval_drv], None, pool)
            .await
            .unwrap();
        jobset
    }

    #[tokio::test]
    async fn finds_the_jobsets_and_check_runs_of_blocked_drvs() {
        let db = DbService::new_in_memory().await.unwrap();
        let pool = &db.pool;
        let (app_path, lib_path) = (path('a', "app"), path('b', "lib"));
        let app = add_drv(pool, &app_path).await;
        let lib = add_drv(pool, &lib_path).await;
        let jobset = add_job(pool, "sha1", "app", &app_path).await;
        insert_check_run_info(1, &app, "repo", "org", pool)
            .await
            .unwrap();

        // Only `app` is a job and has a check run; `lib` is a plain dependency.
        let blocked = [app.clone(), lib];
        assert_eq!(jobsets_of_drvs(&blocked, pool).await.unwrap(), vec![jobset]);
        assert_eq!(
            drvs_with_check_runs(&blocked, pool).await.unwrap(),
            vec![app]
        );
        assert!(jobsets_of_drvs(&[], pool).await.unwrap().is_empty());
    }
}
