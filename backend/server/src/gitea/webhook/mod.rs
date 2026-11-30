mod pull_request;

use std::collections::HashMap;
use std::sync::Arc;

use serde::Deserialize;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::channels::match_push_channels;
use crate::config::{ChannelConfig, ChannelForge};
use crate::db::DbService;
use crate::git::{GitProtocol, GitRepo, GitTask, GitWorkspace};
use crate::gitea::GiteaTask;

#[derive(Debug, Deserialize)]
struct PullRequestPayload {
    action: String,
    number: i64,
    pull_request: PullRequestData,
    repository: Repository,
    #[allow(dead_code)]
    sender: User,
}

#[derive(Debug, Deserialize)]
struct PullRequestData {
    #[allow(dead_code)]
    number: i64,
    title: String,
    state: String,
    head: BranchRef,
    base: BranchRef,
    user: User,
}

#[derive(Debug, Deserialize)]
struct BranchRef {
    sha: String,
    #[serde(rename = "ref")]
    ref_name: String,
    /// Repository the branch lives in (the fork, for fork PRs).
    #[serde(default)]
    repo: Option<BranchRepo>,
}

#[derive(Debug, Deserialize)]
struct BranchRepo {
    owner: User,
    name: String,
}

#[derive(Debug, Deserialize)]
struct IssueCommentPayload {
    action: String,
    issue: Issue,
    comment: Comment,
    repository: Repository,
    sender: User,
}

#[derive(Debug, Deserialize)]
struct Issue {
    number: i64,
    pull_request: Option<serde_json::Value>, // Non-null if this is a PR
}

#[derive(Debug, Deserialize)]
struct Comment {
    id: i64,
    body: String,
    created_at: String,
}

#[derive(Debug, Deserialize)]
struct Repository {
    owner: User,
    name: String,
    #[serde(rename = "html_url")]
    html_url: String,
}

#[derive(Debug, Deserialize)]
struct User {
    id: i64,
    login: String,
}

#[derive(Debug, Deserialize)]
struct PushPayload {
    #[serde(rename = "ref")]
    ref_name: String, // e.g., "refs/heads/main"
    before: String, // SHA before push
    after: String,  // SHA after push
    repository: Repository,
    pusher: User,
    commits: Vec<PushCommit>,
}

#[derive(Debug, Deserialize)]
struct PushCommit {
    #[allow(dead_code)]
    id: String,
    message: String,
    #[allow(dead_code)]
    author: CommitUser,
}

#[derive(Debug, Deserialize)]
struct CommitUser {
    #[allow(dead_code)]
    name: String,
    #[allow(dead_code)]
    email: String,
}

/// Handle Gitea webhook payload
///
/// Gitea uses a GitHub-compatible webhook API, but with some differences:
/// - Uses X-Gitea-Event header instead of X-GitHub-Event
/// - Similar but not identical payload structures
/// - Self-hosted instances have domain-specific configuration
/// - Results are reported through commit statuses
pub async fn handle_webhook_payload(
    event_type: &str,
    payload: serde_json::Value,
    git_sender: mpsc::Sender<GitTask>,
    gitea_sender: mpsc::Sender<GiteaTask>,
    db_service: DbService,
    channels: Arc<HashMap<String, ChannelConfig>>,
    require_approval: bool,
) {
    debug!("Received Gitea webhook event: {}", event_type);

    match event_type {
        "pull_request" => {
            let context = PullRequestContext {
                git_sender: &git_sender,
                gitea_sender,
                db_service,
                require_approval,
            };
            if let Err(e) = handle_pull_request_event(payload, context).await {
                warn!("Failed to handle pull request event: {:?}", e);
            }
        },
        "push" => {
            if let Err(e) = handle_push_event(payload, git_sender, channels).await {
                warn!("Failed to handle push event: {:?}", e);
            }
        },
        "issue_comment" => {
            if let Err(e) = handle_issue_comment_event(payload, gitea_sender).await {
                warn!("Failed to handle issue comment event: {:?}", e);
            }
        },
        "pull_request_review" => {
            debug!("Gitea PR review webhook (ignoring for now)");
            // Review approvals could trigger auto-merge in the future
        },
        _ => {
            warn!("Unhandled Gitea webhook event type: {}", event_type);
        },
    }
}

/// What a pull request event needs besides its payload.
struct PullRequestContext<'a> {
    git_sender: &'a mpsc::Sender<GitTask>,
    gitea_sender: mpsc::Sender<GiteaTask>,
    db_service: DbService,
    require_approval: bool,
}

async fn handle_pull_request_event(
    payload: serde_json::Value,
    context: PullRequestContext<'_>,
) -> anyhow::Result<()> {
    let PullRequestContext {
        git_sender,
        gitea_sender,
        db_service,
        require_approval,
    } = context;
    let event: PullRequestPayload = serde_json::from_value(payload)?;
    pull_request::maybe_queue_evaluation(&event, require_approval, git_sender).await?;

    let domain = extract_domain(&event.repository.html_url);
    let owner = &event.repository.owner.login;
    let repo_name = &event.repository.name;
    let pr_number = event.number;

    // Store/update PR in database
    crate::db::gitea::upsert_pull_request(
        pr_number,
        owner,
        repo_name,
        &domain,
        &event.pull_request.head.sha,
        &event.pull_request.base.sha,
        &event.pull_request.title,
        &event.pull_request.user.login,
        &event.pull_request.state,
        &db_service.pool,
    )
    .await?;

    // Trigger auto-merge check on certain actions
    match event.action.as_str() {
        "opened" | "synchronized" | "synchronize" | "reopened" => {
            info!(
                "Triggering auto-merge check for PR #{} in {}/{}",
                pr_number, owner, repo_name
            );
            gitea_sender
                .send(GiteaTask::CheckAutoMerge {
                    domain: domain.to_string(),
                    owner: owner.to_string(),
                    repo_name: repo_name.to_string(),
                    pr_number,
                })
                .await?;
        },
        "closed" => {
            if event.pull_request.state == "closed" {
                debug!("PR #{} was closed, no action needed", pr_number);
            } else {
                debug!("PR #{} was merged, no action needed", pr_number);
            }
        },
        _ => {
            debug!(
                "PR #{} action '{}' doesn't trigger auto-merge check",
                pr_number, event.action
            );
        },
    }

    Ok(())
}

async fn handle_issue_comment_event(
    payload: serde_json::Value,
    gitea_sender: mpsc::Sender<GiteaTask>,
) -> anyhow::Result<()> {
    let event: IssueCommentPayload = serde_json::from_value(payload)?;

    // Only process PR comments
    if event.issue.pull_request.is_none() {
        debug!("Comment is not on a pull request, ignoring");
        return Ok(());
    }

    // Only process "created" comments
    if event.action != "created" {
        debug!(
            "Comment action '{}' is not 'created', ignoring",
            event.action
        );
        return Ok(());
    }

    // Check if this is a merge command
    if let Some(command) = crate::forge::comment_command::parse_comment_command(&event.comment.body)
    {
        let domain = extract_domain(&event.repository.html_url);

        info!(
            "Detected merge command {:?} from {} on PR #{} in {}/{}",
            command,
            event.sender.login,
            event.issue.number,
            event.repository.owner.login,
            event.repository.name
        );

        // Parse the created_at timestamp
        let comment_created_at = chrono::DateTime::parse_from_rfc3339(&event.comment.created_at)
            .ok()
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .unwrap_or_else(chrono::Utc::now);

        gitea_sender
            .send(GiteaTask::ProcessMergeCommand {
                domain: domain.to_string(),
                owner: event.repository.owner.login,
                repo_name: event.repository.name,
                pr_number: event.issue.number,
                comment_id: event.comment.id,
                requester_id: event.sender.id,
                requester_login: event.sender.login,
                body: event.comment.body,
                comment_created_at,
            })
            .await?;
    }

    Ok(())
}

async fn handle_push_event(
    payload: serde_json::Value,
    git_sender: mpsc::Sender<GitTask>,
    channels: Arc<HashMap<String, ChannelConfig>>,
) -> anyhow::Result<()> {
    let event: PushPayload = serde_json::from_value(payload)?;

    // A branch-deletion push delivers `after = "0000…"`; nothing to eval.
    let after_is_zero = event.after.bytes().all(|b| b == b'0');
    if after_is_zero {
        debug!(
            event = "gitea_push_branch_deleted",
            "ignoring branch deletion"
        );
        return Ok(());
    }

    // Extract branch name from ref (e.g., "refs/heads/main" -> "main")
    let Some(branch) = event.ref_name.strip_prefix("refs/heads/") else {
        debug!(
            event = "gitea_push_non_branch_ref",
            ref_field = event.ref_name,
            "ignoring non-branch push"
        );
        return Ok(());
    };

    let domain = extract_domain(&event.repository.html_url);
    let owner = event.repository.owner.login.clone();
    let repo_name = event.repository.name.clone();

    info!(
        "Push to {} on branch '{}' in {}/{}: {} -> {} by {}",
        domain,
        branch,
        owner,
        repo_name,
        &event.before[..8.min(event.before.len())],
        &event.after[..8.min(event.after.len())],
        event.pusher.login
    );

    if !event.commits.is_empty() {
        info!(
            "Push includes {} commit(s), latest: {}",
            event.commits.len(),
            event
                .commits
                .last()
                .map(|c| c.message.lines().next().unwrap_or(""))
                .unwrap_or("")
        );
    }

    // Release-channel routing: if any channel watches this branch on
    // this Gitea instance, schedule a checkout so the eval pipeline can
    // run; the ChannelService (PR 3) makes the actual promotion decision.
    let forge = ChannelForge::Gitea {
        domain: domain.clone(),
    };
    let matches = match_push_channels(&channels, &forge, &owner, &repo_name, branch);
    if matches.is_empty() {
        debug!(
            event = "gitea_push_no_channel_match",
            owner = %owner,
            repo = %repo_name,
            branch = %branch,
            "no release channel matches push"
        );
        return Ok(());
    }

    info!(
        event = "gitea_push_channel_match",
        owner = %owner,
        repo = %repo_name,
        branch = %branch,
        sha = %event.after,
        channels = matches.len(),
        "push to tracking-branch matched release channel(s); scheduling eval"
    );

    let repo = GitRepo {
        protocol: GitProtocol::Https,
        domain,
        owner: owner.clone(),
        repo: repo_name.clone(),
    };
    let workspace = GitWorkspace::from_git_repo(repo, &event.after);
    if let Err(e) = git_sender.send(GitTask::Checkout(workspace)).await {
        warn!(
            event = "gitea_push_checkout_send_failed",
            error = %e,
            "failed to enqueue GitTask::Checkout"
        );
    }

    Ok(())
}

/// Extract domain from Gitea repository HTML URL
fn extract_domain(html_url: &str) -> String {
    html_url
        .strip_prefix("https://")
        .or_else(|| html_url.strip_prefix("http://"))
        .and_then(|s| s.split('/').next())
        .unwrap_or("gitea.local")
        .to_string()
}
