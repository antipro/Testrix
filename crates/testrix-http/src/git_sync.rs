use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Result of authenticating with a `node-web` server for Git Sync.
#[derive(Debug, Clone)]
pub struct SyncLoginResult {
    pub token: String,
    pub email: String,
}

/// Summary of a remote Git Sync repository on `node-web`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSyncRepoSummary {
    pub slug: String,
    pub name: String,
    #[serde(default)]
    pub head_oid: Option<String>,
    #[serde(default)]
    pub recent_commits: usize,
    #[serde(default)]
    pub updated_at: String,
}

/// Full file tree and HEAD commit OID fetched from a `node-web` Git Sync repository.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSyncState {
    pub slug: String,
    pub name: String,
    #[serde(default)]
    pub head_oid: Option<String>,
    #[serde(default)]
    pub unchanged: bool,
    #[serde(default)]
    pub files: BTreeMap<String, String>,
}

/// Result of pushing a merged tree to `node-web`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSyncPushResult {
    pub slug: String,
    #[serde(default)]
    pub head_oid: Option<String>,
    #[serde(default)]
    pub committed: bool,
    #[serde(default)]
    pub files_count: usize,
}

#[derive(Debug, Deserialize)]
struct ApiErrorBody {
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LoginUserBody {
    email: String,
}

#[derive(Debug, Deserialize)]
struct LoginResponseBody {
    token: Option<String>,
    user: Option<LoginUserBody>,
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ListReposResponse {
    repos: Vec<RemoteSyncRepoSummary>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PushSyncBody<'a> {
    expected_head_oid: Option<&'a str>,
    files: &'a BTreeMap<String, String>,
    deleted_paths: &'a [String],
    replace_tree: bool,
    message: &'a str,
    name: &'a str,
}

/// Error returned by Git Sync HTTP operations against `node-web`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitSyncError {
    /// HTTP 401 Unauthorized (e.g., expired or invalid bearer token).
    Unauthorized(String),
    /// Any other network, HTTP, or serialization error.
    Other(String),
}

impl GitSyncError {
    /// Returns true if the server rejected the request due to missing/expired authentication.
    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Unauthorized(_))
    }
}

impl std::fmt::Display for GitSyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for GitSyncError {}

impl From<String> for GitSyncError {
    fn from(msg: String) -> Self {
        Self::Other(msg)
    }
}

fn normalize_base_url(server_url: &str) -> Result<String, String> {
    let base = server_url.trim().trim_end_matches('/').to_string();
    if base.is_empty() {
        return Err("Sync server URL is required.".to_string());
    }
    Ok(base)
}

async fn extract_sync_error(resp: reqwest::Response) -> GitSyncError {
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let message = if let Ok(parsed) = serde_json::from_str::<ApiErrorBody>(&text)
        && let Some(err) = parsed.error
    {
        err
    } else if text.trim().is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {}", text.trim())
    };
    if status == reqwest::StatusCode::UNAUTHORIZED {
        GitSyncError::Unauthorized(message)
    } else {
        GitSyncError::Other(message)
    }
}

/// Signs in to `node-web` (`POST /api/auth/login`) and returns a bearer token for Git Sync.
pub async fn login_sync_server(
    server_url: &str,
    email: &str,
    password: &str,
) -> Result<SyncLoginResult, String> {
    let base = normalize_base_url(server_url)?;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/api/auth/login"))
        .json(&serde_json::json!({
            "email": email.trim(),
            "password": password,
        }))
        .send()
        .await
        .map_err(|e| format!("Failed connecting to sync server: {e}"))?;

    let status = resp.status();
    let body_text = resp.text().await.unwrap_or_default();
    let parsed: LoginResponseBody = serde_json::from_str(&body_text)
        .map_err(|e| format!("Invalid login response ({status}): {e}"))?;

    if !status.is_success() {
        return Err(parsed
            .error
            .unwrap_or_else(|| format!("Login failed with HTTP {status}")));
    }

    let token = parsed
        .token
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| "Server did not return an auth token".to_string())?;
    let user_email = parsed
        .user
        .map(|u| u.email)
        .unwrap_or_else(|| email.trim().to_string());

    Ok(SyncLoginResult {
        token,
        email: user_email,
    })
}

/// Lists Git Sync repositories owned by the authenticated user on `node-web`.
pub async fn list_remote_sync_repos(
    server_url: &str,
    token: &str,
) -> Result<Vec<RemoteSyncRepoSummary>, GitSyncError> {
    let base = normalize_base_url(server_url)?;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base}/api/sync/repos"))
        .bearer_auth(token.trim())
        .send()
        .await
        .map_err(|e| GitSyncError::Other(format!("Failed fetching sync repos: {e}")))?;

    if !resp.status().is_success() {
        return Err(extract_sync_error(resp).await);
    }

    let parsed: ListReposResponse = resp
        .json()
        .await
        .map_err(|e| GitSyncError::Other(format!("Invalid sync repos response: {e}")))?;
    Ok(parsed.repos)
}

/// Fetches the current file tree and HEAD commit OID for `repo_slug` on `node-web`
/// (creating the remote repo if it does not exist yet).
pub async fn fetch_remote_sync_state(
    server_url: &str,
    token: &str,
    repo_slug: &str,
    known_head_oid: Option<&str>,
) -> Result<RemoteSyncState, GitSyncError> {
    let base = normalize_base_url(server_url)?;
    let slug = repo_slug.trim();
    if slug.is_empty() {
        return Err(GitSyncError::Other(
            "Sync repository slug is required.".to_string(),
        ));
    }
    let client = reqwest::Client::new();
    let mut url = format!("{base}/api/sync/repos/{slug}/state?create=1");
    if let Some(oid) = known_head_oid.map(str::trim).filter(|s| !s.is_empty()) {
        url.push_str(&format!("&knownHeadOid={oid}"));
    }
    let resp = client
        .get(url)
        .bearer_auth(token.trim())
        .send()
        .await
        .map_err(|e| GitSyncError::Other(format!("Failed fetching remote sync state: {e}")))?;

    if !resp.status().is_success() {
        return Err(extract_sync_error(resp).await);
    }

    resp.json::<RemoteSyncState>()
        .await
        .map_err(|e| GitSyncError::Other(format!("Invalid remote sync state JSON: {e}")))
}

/// Pushes changed and deleted files to `node-web` (`POST /api/sync/repos/:slug/push`) with
/// optimistic concurrency checking against `expected_head_oid`.
pub async fn push_merged_sync_state(
    server_url: &str,
    token: &str,
    repo_slug: &str,
    expected_head_oid: Option<&str>,
    changed_files: &BTreeMap<String, String>,
    deleted_paths: &[String],
    replace_tree: bool,
    message: &str,
) -> Result<RemoteSyncPushResult, GitSyncError> {
    let base = normalize_base_url(server_url)?;
    let slug = repo_slug.trim();
    if slug.is_empty() {
        return Err(GitSyncError::Other(
            "Sync repository slug is required.".to_string(),
        ));
    }
    let client = reqwest::Client::new();
    let body = PushSyncBody {
        expected_head_oid,
        files: changed_files,
        deleted_paths,
        replace_tree,
        message,
        name: slug,
    };

    let resp = client
        .post(format!("{base}/api/sync/repos/{slug}/push"))
        .bearer_auth(token.trim())
        .json(&body)
        .send()
        .await
        .map_err(|e| GitSyncError::Other(format!("Failed pushing sync state: {e}")))?;

    if !resp.status().is_success() {
        return Err(extract_sync_error(resp).await);
    }

    resp.json::<RemoteSyncPushResult>()
        .await
        .map_err(|e| GitSyncError::Other(format!("Invalid sync push response JSON: {e}")))
}

/// Deletes a Git Sync repository on `node-web` (`DELETE /api/sync/repos/:slug`).
pub async fn delete_remote_sync_repo(
    server_url: &str,
    token: &str,
    repo_slug: &str,
) -> Result<(), GitSyncError> {
    let base = normalize_base_url(server_url)?;
    let slug = repo_slug.trim();
    if slug.is_empty() {
        return Ok(());
    }
    let client = reqwest::Client::new();
    let resp = client
        .delete(format!("{base}/api/sync/repos/{slug}"))
        .bearer_auth(token.trim())
        .send()
        .await
        .map_err(|e| GitSyncError::Other(format!("Failed deleting remote sync repo: {e}")))?;

    if resp.status() == reqwest::StatusCode::NOT_FOUND || resp.status().is_success() {
        Ok(())
    } else {
        Err(extract_sync_error(resp).await)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    async fn spawn_mock_status_server(status_line: &str, body: &str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status_line = status_line.to_string();
        let body = body.to_string();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });
        format!("http://{addr}")
    }

    #[test]
    fn fetch_remote_sync_state_returns_unauthorized_on_401() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let base = spawn_mock_status_server(
                "401 Unauthorized",
                r#"{"error":"Authentication required"}"#,
            )
            .await;
            let err = fetch_remote_sync_state(&base, "expired-tok", "workspace", None)
                .await
                .unwrap_err();
            assert_eq!(
                err,
                GitSyncError::Unauthorized("Authentication required".to_string())
            );
            assert!(err.is_unauthorized());
        });
    }

    #[test]
    fn push_merged_sync_state_returns_other_on_500() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let base = spawn_mock_status_server(
                "500 Internal Server Error",
                r#"{"error":"Database unavailable"}"#,
            )
            .await;
            let files = BTreeMap::new();
            let err =
                push_merged_sync_state(&base, "tok", "workspace", None, &files, &[], false, "msg")
                    .await
                    .unwrap_err();
            assert_eq!(
                err,
                GitSyncError::Other("Database unavailable".to_string())
            );
            assert!(!err.is_unauthorized());
        });
    }
}
