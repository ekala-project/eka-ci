//! Startup sync of GitHub App installations and their repositories.

use futures::stream::TryStreamExt;
use octocrab::Octocrab;
use octocrab::models::Installation;
use tokio::pin;
use tracing::{debug, info, warn};

use crate::db::DbService;
use crate::github::GitHubApps;

/// Discover the installations of every registered app and persist them,
/// with their repositories, to the database.
pub(super) async fn sync_installations(db_service: &DbService, apps: &GitHubApps) {
    let installations = apps.discover_installations().await;
    debug!("Installations: {:?}", &installations);
    info!("Syncing {} installations to database", installations.len());
    for installation in &installations {
        sync_installation(db_service, apps, installation).await;
    }
}

async fn sync_installation(db_service: &DbService, apps: &GitHubApps, installation: &Installation) {
    let id = installation.id.0;
    let login = &installation.account.login;
    if let Err(e) = db_service
        .upsert_installation(id as i64, &installation.account.r#type, login)
        .await
    {
        warn!("Failed to persist installation {id} ({login}): {e:?}");
        return;
    }
    debug!("Persisted installation {id} ({login})");

    // Use the installation-scoped client of the app owning this
    // installation to access the /installation/repositories endpoint.
    let installation_octo = match apps.for_installation(id) {
        Ok(octo) => octo,
        Err(e) => {
            warn!("Failed to create installation client for {id} ({login}): {e:?}");
            return;
        },
    };
    let repo_count = sync_repositories(db_service, &installation_octo, id).await;
    info!("Synced {repo_count} repositories for installation {id} ({login})");
}

/// Persist the repositories visible to an installation; returns how many
/// were stored.
async fn sync_repositories(db_service: &DbService, octo: &Octocrab, installation_id: u64) -> usize {
    let repos_page: octocrab::Page<octocrab::models::Repository> =
        match octo.get("/installation/repositories", None::<&()>).await {
            Ok(page) => page,
            Err(e) => {
                warn!("Failed to fetch repositories for installation {installation_id}: {e:?}");
                return 0;
            },
        };
    let repos_stream = repos_page.into_stream(octo);
    pin!(repos_stream);
    let mut repo_count = 0;
    while let Some(repo_result) = repos_stream.try_next().await.transpose() {
        let repo = match repo_result {
            Ok(repo) => repo,
            Err(e) => {
                warn!("Error fetching repository for installation {installation_id}: {e:?}");
                continue;
            },
        };
        let repo_owner = repo.owner.as_ref().map(|o| o.login.as_str()).unwrap_or("");
        if let Err(e) = db_service
            .upsert_installation_repository(
                installation_id as i64,
                repo.id.0 as i64,
                &repo.name,
                repo_owner,
            )
            .await
        {
            warn!(
                "Failed to persist repository {}/{} for installation {installation_id}: {e:?}",
                repo_owner, repo.name
            );
        } else {
            repo_count += 1;
        }
    }
    repo_count
}
