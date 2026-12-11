//! Proposing a change to a repository as a pull request, through the REST API (the control plane
//! has no git CLI): the changed files are committed on a new branch that starts at the commit the
//! change was made from, and a pull request asks to merge it into the branch that commit is on.
//! Doctor (PRD 009 Phase 2) opens one for a GitHub import it fixed.
//!
//! Starting at that commit, never at the branch's head, keeps the change to exactly the files it
//! names: anything pushed to the branch since stays as it is, and GitHub shows any conflict.

use serde::Deserialize;
use serde_json::json;
use tracing::instrument;

use crate::error::{Error, Result};
use crate::service::{GitHubService, is_commit_sha, validate_branch_name, validate_repo_full_name};

/// A file's whole new content, at its path from the repository's root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub content: String,
}

/// What to propose, and where.
#[derive(Debug, Clone)]
pub struct PullRequest {
    /// `owner/repo`.
    pub repo: String,
    /// The branch the change is proposed for.
    pub base_branch: String,
    /// The commit the change was made from; the new branch starts here.
    pub base_sha: String,
    /// The branch the change is committed on; it must not exist yet.
    pub head_branch: String,
    pub title: String,
    pub body: String,
    pub commit_message: String,
    pub files: Vec<FileChange>,
}

/// The mode of a file that is not in the base tree, or whose mode cannot be read.
const REGULAR_FILE: &str = "100644";

#[derive(Deserialize)]
struct Tree {
    tree: Vec<TreeEntry>,
}

#[derive(Deserialize)]
struct TreeEntry {
    path: String,
    mode: String,
}

#[derive(Deserialize)]
struct Created {
    sha: String,
}

#[derive(Deserialize)]
struct Opened {
    html_url: String,
}

impl GitHubService {
    /// Commits `files` on a new branch from `base_sha` and opens a pull request into
    /// `base_branch`. Returns the pull request's web address.
    #[instrument(skip(self, token, change), fields(repo = %change.repo, head = %change.head_branch))]
    pub async fn open_pull_request(&self, token: &str, change: &PullRequest) -> Result<String> {
        validate_repo_full_name(&change.repo)?;
        validate_branch_name(&change.base_branch)?;
        validate_branch_name(&change.head_branch)?;
        if !is_commit_sha(&change.base_sha) {
            return Err(Error::GitHubApi {
                status: 0,
                message: format!("{:?} is not a commit sha", change.base_sha),
            });
        }
        if change.files.is_empty() {
            return Err(Error::GitHubApi {
                status: 0,
                message: "a pull request needs at least one changed file".into(),
            });
        }
        let repo = &change.repo;
        let api = &self.api_client;

        let modes = self.file_modes(token, repo, &change.base_sha).await;
        let entries: Vec<serde_json::Value> = change
            .files
            .iter()
            .map(|file| {
                let mode = modes
                    .iter()
                    .find(|entry| entry.path == file.path)
                    .map_or(REGULAR_FILE, |entry| entry.mode.as_str());
                json!({"path": file.path, "mode": mode, "type": "blob", "content": file.content})
            })
            .collect();

        let tree: Created = api
            .post_json_authed(
                &format!("/repos/{repo}/git/trees"),
                token,
                &json!({"base_tree": change.base_sha, "tree": entries}),
            )
            .await?;
        let commit: Created = api
            .post_json_authed(
                &format!("/repos/{repo}/git/commits"),
                token,
                &json!({
                    "message": change.commit_message,
                    "tree": tree.sha,
                    "parents": [change.base_sha],
                }),
            )
            .await?;
        let _: serde_json::Value = api
            .post_json_authed(
                &format!("/repos/{repo}/git/refs"),
                token,
                &json!({"ref": format!("refs/heads/{}", change.head_branch), "sha": commit.sha}),
            )
            .await?;
        let opened: Opened = api
            .post_json_authed(
                &format!("/repos/{repo}/pulls"),
                token,
                &json!({
                    "title": change.title,
                    "head": change.head_branch,
                    "base": change.base_branch,
                    "body": change.body,
                }),
            )
            .await?;
        Ok(opened.html_url)
    }

    /// The modes of the files at `commit`, so a changed executable stays executable. Empty when
    /// the tree cannot be read (or GitHub cut it short): every file is then a regular file.
    async fn file_modes(&self, token: &str, repo: &str, commit: &str) -> Vec<TreeEntry> {
        self.api_client
            .get_authed_params::<Tree>(
                &format!("/repos/{repo}/git/trees/{commit}"),
                token,
                &[("recursive", "1")],
            )
            .await
            .map(|tree| tree.tree)
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GitHubConfig;
    use mockito::Matcher;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn svc(api: &str) -> GitHubService {
        let cfg = GitHubConfig {
            client_id: "id".into(),
            client_secret: "secret".into(),
            callback_url: "https://example.com/cb".into(),
            oauth_state_secret: "test-oauth-secret-key-32bytes!!".into(),
            central_callback_url: None,
            clone_timeout_secs: 30,
            clone_max_size_bytes: 1024,
        };
        GitHubService::with_base_urls(cfg, "https://github.com", api).unwrap()
    }

    fn change() -> PullRequest {
        PullRequest {
            repo: "acme/agent".into(),
            base_branch: "main".into(),
            base_sha: SHA.into(),
            head_branch: "nasiko-doctor/abc123".into(),
            title: "Doctor: 2 fixes".into(),
            body: "body".into(),
            commit_message: "Fix the agent".into(),
            files: vec![
                FileChange {
                    path: "main.py".into(),
                    content: "fixed\n".into(),
                },
                FileChange {
                    path: "run.sh".into(),
                    content: "#!/bin/sh\n".into(),
                },
            ],
        }
    }

    #[tokio::test]
    async fn a_pull_request_is_a_tree_a_commit_a_branch_and_a_pull_from_the_base_commit() {
        let mut server = mockito::Server::new_async().await;
        let modes = server
            .mock("GET", format!("/repos/acme/agent/git/trees/{SHA}").as_str())
            .match_query(Matcher::UrlEncoded("recursive".into(), "1".into()))
            .with_body(r#"{"tree":[{"path":"main.py","mode":"100644"},{"path":"run.sh","mode":"100755"}]}"#)
            .create_async()
            .await;
        let tree = server
            .mock("POST", "/repos/acme/agent/git/trees")
            .match_header("authorization", "Bearer tok")
            .match_body(Matcher::PartialJson(serde_json::json!({
                "base_tree": SHA,
                "tree": [
                    {"path": "main.py", "mode": "100644", "type": "blob", "content": "fixed\n"},
                    {"path": "run.sh", "mode": "100755", "type": "blob", "content": "#!/bin/sh\n"},
                ],
            })))
            .with_status(201)
            .with_body(r#"{"sha":"tree1"}"#)
            .create_async()
            .await;
        let commit = server
            .mock("POST", "/repos/acme/agent/git/commits")
            .match_body(Matcher::PartialJson(
                serde_json::json!({"tree": "tree1", "parents": [SHA]}),
            ))
            .with_status(201)
            .with_body(r#"{"sha":"commit1"}"#)
            .create_async()
            .await;
        let branch = server
            .mock("POST", "/repos/acme/agent/git/refs")
            .match_body(Matcher::PartialJson(serde_json::json!({
                "ref": "refs/heads/nasiko-doctor/abc123", "sha": "commit1",
            })))
            .with_status(201)
            .with_body("{}")
            .create_async()
            .await;
        let pull = server
            .mock("POST", "/repos/acme/agent/pulls")
            .match_body(Matcher::PartialJson(serde_json::json!({
                "head": "nasiko-doctor/abc123", "base": "main",
            })))
            .with_status(201)
            .with_body(r#"{"html_url":"https://github.com/acme/agent/pull/7"}"#)
            .create_async()
            .await;

        let url = svc(&server.url())
            .open_pull_request("tok", &change())
            .await
            .unwrap();
        assert_eq!(url, "https://github.com/acme/agent/pull/7");
        for mock in [modes, tree, commit, branch, pull] {
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn a_refused_branch_stops_before_any_pull_request() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock(
                "GET",
                Matcher::Regex("^/repos/acme/agent/git/trees/".into()),
            )
            .with_status(404)
            .create_async()
            .await;
        server
            .mock("POST", "/repos/acme/agent/git/trees")
            .with_status(201)
            .with_body(r#"{"sha":"tree1"}"#)
            .create_async()
            .await;
        server
            .mock("POST", "/repos/acme/agent/git/commits")
            .with_status(201)
            .with_body(r#"{"sha":"commit1"}"#)
            .create_async()
            .await;
        server
            .mock("POST", "/repos/acme/agent/git/refs")
            .with_status(422)
            .with_body(r#"{"message":"Reference already exists"}"#)
            .create_async()
            .await;
        let pull = server
            .mock("POST", "/repos/acme/agent/pulls")
            .expect(0)
            .create_async()
            .await;

        let err = svc(&server.url())
            .open_pull_request("tok", &change())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Reference already exists"),
            "{err}"
        );
        pull.assert_async().await;
    }

    #[tokio::test]
    async fn a_base_that_is_not_a_commit_sha_is_refused_before_any_request() {
        let mut bad = change();
        bad.base_sha = "main".into();
        assert!(
            svc("http://127.0.0.1:9")
                .open_pull_request("tok", &bad)
                .await
                .is_err()
        );
    }
}
