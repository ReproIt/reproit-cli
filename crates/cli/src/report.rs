//! `reproit check` results to Repro It Cloud: `POST /v1/checks/report` with the commit and branch
//! from git. Cloud closes the tickets of checks that pass on `main`.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use reproit_engine::CheckReport;

use crate::project::Project;

/// Reads one line of `git <args>` output in `root`.
fn git(root: &Path, args: &[&str]) -> Result<String> {
    let out =
        Command::new("git").args(args).current_dir(root).output().context("cannot run git")?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The branch of a CI job from GitHub Actions, GitLab CI, or Buildkite. The source branch of a
/// pull or merge request comes first. GitHub sets its variable to an empty text on a push.
#[must_use]
pub fn ci_branch(env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let names = [
        "GITHUB_HEAD_REF",
        "GITHUB_REF_NAME",
        "CI_MERGE_REQUEST_SOURCE_BRANCH_NAME",
        "CI_COMMIT_REF_NAME",
        "BUILDKITE_BRANCH",
    ];
    names.iter().find_map(|name| env(name).filter(|branch| !branch.is_empty()))
}

/// The commit and the branch. CI checks out a detached HEAD, so the branch then comes from the
/// variables of the CI service.
///
/// # Errors
/// The folder is not in a git repository, or no branch is known.
fn commit_and_branch(root: &Path) -> Result<(String, String)> {
    let commit = git(root, &["rev-parse", "HEAD"])?;
    let mut branch = git(root, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if branch == "HEAD" {
        branch = ci_branch(&|name| std::env::var(name).ok())
            .context("detached HEAD and no CI branch variable")?;
    }
    Ok((commit, branch))
}

/// Posts the results (of the Cloud `baseline`, which Cloud does not keep) and returns the line
/// to print.
///
/// # Errors
/// git, the API key, or the request fails.
pub async fn send(project: &Project, results: &[CheckReport], baseline: bool) -> Result<String> {
    if results.is_empty() {
        // The smallest read lets Cloud refuse a revoked key, which must not leave CI green.
        project.cloud()?.baseline(None, 1).await.context("cannot reach Repro It Cloud")?;
        return Ok("no checks to report to Repro It Cloud, and it accepts the API key".to_owned());
    }
    let (commit, branch) = commit_and_branch(&project.root)?;
    let sent = project.cloud()?.report(&commit, &branch, results, baseline).await;
    sent.context("cannot report to Repro It Cloud")?;
    Ok(format!("reported {} checks to Repro It Cloud ({branch} at {commit})", results.len()))
}
