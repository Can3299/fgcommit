//! Remote operations: listing and editing remotes, fetch,
//! pull (fast-forward or merge commit), push and force push against a
//! selected remote, plus the local-only sync graph comparing the
//! current branch with `<remote>/<branch>`.
//!
//! All transport goes through libgit2 (`git2` with the `https` and
//! `ssh` features). The system `git` binary is never invoked; the one
//! exception is libgit2's own `credential.helper` support, which runs
//! the helper program the user configured for their repository.
//!
//! Credentials are resolved before any background task starts: the
//! interactive password/token is collected by the UI, passed in as a
//! [`SessionCredential`], and only ever lives in memory for the
//! session. libgit2 callbacks run on the background thread and can
//! never prompt. TLS verification follows the user's Git configuration:
//! `http.sslVerify` (and URL-scoped `http.<url>.sslVerify`) can disable
//! X.509 verification for the configured remote host. In every other
//! case the `certificate_check` callback passes through to libgit2's
//! built-in verification, so invalid certificates still abort the
//! operation. SSH host-key verification is never bypassed by HTTP
//! settings.

use anyhow::{Context, Result};
use git2::build::CheckoutBuilder;
use git2::{
    BranchType, CertificateCheckStatus, Cred, CredentialType, FetchOptions, PushOptions,
    RemoteCallbacks, Repository, Sort,
};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Maximum number of commits kept in each sync-graph lane. Ahead/behind
/// counts stay exact (bounded walks); only the displayed lists cap.
pub const SYNC_LIST_CAP: usize = 20;
/// Safety bound for the revwalk counting ahead/behind commits.
const MAX_SYNC_WALK: usize = 10_000;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// One configured remote: its name and (fetch/push) URLs as stored in
/// the repository configuration. URLs may embed credentials; callers
/// must pass anything user-visible through [`redact_url`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteInfo {
    pub name: String,
    pub url: Option<String>,
    pub push_url: Option<String>,
}

/// Commit row shown in a sync-graph lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncCommit {
    pub oid: String,
    pub short_id: String,
    pub subject: String,
}

/// How the local branch relates to `<remote>/<branch>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncStateKind {
    /// The repository has no remotes at all.
    NoRemotes,
    /// HEAD is detached at a commit (no local branch to compare).
    Detached,
    /// HEAD is an unborn branch (no commits yet).
    Unborn,
    /// `<remote>/<branch>` does not exist locally yet.
    NoRemoteBranch,
    /// Local and remote branch tips are identical.
    UpToDate,
    /// Local branch has commits the remote branch lacks.
    Ahead,
    /// Remote branch has commits the local branch lacks.
    Behind,
    /// Both sides have commits the other lacks.
    Diverged,
}

impl SyncStateKind {
    /// Short banner label for the sync graph.
    pub fn label(self) -> &'static str {
        match self {
            SyncStateKind::NoRemotes => "No remotes configured",
            SyncStateKind::Detached => "Detached HEAD",
            SyncStateKind::Unborn => "Unborn branch",
            SyncStateKind::NoRemoteBranch => "No remote branch",
            SyncStateKind::UpToDate => "Up to date",
            SyncStateKind::Ahead => "Ahead of remote",
            SyncStateKind::Behind => "Behind remote",
            SyncStateKind::Diverged => "Diverged",
        }
    }
}

/// Local branch versus `<remote>/<branch>` comparison, computed from
/// local refs only (never touches the network).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncGraph {
    pub remote_name: Option<String>,
    pub local_branch: Option<String>,
    pub remote_ref: Option<String>,
    pub local_oid: Option<String>,
    pub remote_oid: Option<String>,
    pub merge_base: Option<SyncCommit>,
    pub local_only: Vec<SyncCommit>,
    pub remote_only: Vec<SyncCommit>,
    pub ahead: usize,
    pub behind: usize,
    pub state: SyncStateKind,
}

impl SyncGraph {
    fn empty(state: SyncStateKind) -> Self {
        Self {
            remote_name: None,
            local_branch: None,
            remote_ref: None,
            local_oid: None,
            remote_oid: None,
            merge_base: None,
            local_only: Vec::new(),
            remote_only: Vec::new(),
            ahead: 0,
            behind: 0,
            state,
        }
    }
}

/// Configured git identity (`user.name` / `user.email`), if any.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitIdentity {
    pub name: Option<String>,
    pub email: Option<String>,
}

/// One saved identity preset (display name + email) the user can switch
/// between. Presets are application preferences persisted in the local
/// store; they never carry passwords or tokens. Switching a preset
/// writes its name/email to the current repository's local git config
/// (see [`set_identity`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityProfile {
    pub name: String,
    pub email: String,
}

impl IdentityProfile {
    /// The preset as a fully populated [`GitIdentity`].
    pub fn as_identity(&self) -> GitIdentity {
        GitIdentity {
            name: Some(self.name.clone()),
            email: Some(self.email.clone()),
        }
    }
}

impl GitIdentity {
    /// This identity as a saved preset, when both fields are set.
    pub fn as_profile(&self) -> Option<IdentityProfile> {
        match (&self.name, &self.email) {
            (Some(name), Some(email)) => Some(IdentityProfile {
                name: name.clone(),
                email: email.clone(),
            }),
            _ => None,
        }
    }
}

/// Everything the Remote panel renders in one local snapshot: the
/// remote list, the effective remote (selected or default), the sync
/// graph for it, the git identity and whether a credential helper is
/// configured. Loaded without any network access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSnapshot {
    pub remotes: Vec<RemoteInfo>,
    pub effective_remote: Option<String>,
    pub sync: SyncGraph,
    pub identity: GitIdentity,
    pub has_credential_helper: bool,
}

/// Outcome of a successful pull.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullOutcome {
    pub kind: PullOutcomeKind,
    pub message: String,
    pub oid: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullOutcomeKind {
    FastForward,
    MergeCommit,
    UpToDate,
    AheadOnly,
}

/// Plan shown in the force-push confirmation dialog: the exact refspec
/// that will be pushed and the remote tip it was prepared against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForcePushPlan {
    pub refspec: String,
    pub branch: String,
    pub remote_name: String,
    pub local_oid: String,
    pub remote_tip: Option<String>,
}

/// Outcome of a successful push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushOutcome {
    pub refspec: String,
    pub branch: String,
    pub remote_name: String,
    pub remote_tip_before: Option<String>,
    pub set_upstream: bool,
}

/// Non-secret, per-repository/per-remote credential preferences. This
/// is the only credential data ever persisted (in the existing 0600
/// repositories store); passwords and tokens never reach disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCredentialPreference {
    /// Canonical repository workdir these settings belong to.
    pub repo: String,
    /// Remote name these settings belong to.
    pub remote: String,
    /// Preferred username, if the user saved one.
    pub username: Option<String>,
    /// Auth kind label: `ssh-agent`, `credential-helper`, `ssh-key`,
    /// `password` or `none`.
    pub auth_kind: String,
    /// Per-remote SSH private key path, if configured.
    pub ssh_key_path: Option<String>,
}

/// Session-only credentials collected interactively by the UI before a
/// background remote operation starts. Never persisted, never logged.
#[derive(Clone)]
pub struct SessionCredential {
    pub username: Option<String>,
    pub password: Option<String>,
    pub ssh_key_path: Option<PathBuf>,
}

impl fmt::Debug for SessionCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionCredential")
            .field("username", &self.username)
            .field(
                "password",
                &self.password.as_ref().map(|_| "***redacted***"),
            )
            .field("ssh_key_path", &self.ssh_key_path)
            .finish()
    }
}

/// Marker error wrapped into the `anyhow` chain when a remote operation
/// failed because authentication could not be supplied. The UI checks
/// for it (via [`is_auth_required`]) to re-prompt exactly once.
#[derive(Debug)]
pub struct AuthRequiredError;

impl fmt::Display for AuthRequiredError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("authentication required")
    }
}

impl std::error::Error for AuthRequiredError {}

/// Whether `err` (or anything in its chain) marks an authentication
/// failure that should trigger the one interactive re-prompt.
pub fn is_auth_required(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.is::<AuthRequiredError>())
}

fn auth_required(context: String) -> anyhow::Error {
    anyhow::Error::new(AuthRequiredError).context(context)
}

// ---------------------------------------------------------------------------
// URL helpers (pure)
// ---------------------------------------------------------------------------

/// First 8 characters of an oid string, when available.
pub fn short_id(oid: &str) -> String {
    oid.get(..8).unwrap_or(oid).to_string()
}

/// Whether `url` uses SSH transport (`ssh://...` or scp-like
/// `user@host:path` syntax).
pub fn is_ssh_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.contains("://") {
        let scheme = trimmed.split("://").next().unwrap_or("");
        return matches!(
            scheme.to_ascii_lowercase().as_str(),
            "ssh" | "git+ssh" | "ssh+git"
        );
    }
    // Scp-like syntax: `user@host:path` with no scheme and no local
    // Windows drive shape. A local path like `./repo` has no `@`
    // before the first `:` (and usually no `:` at all).
    let Some(at) = trimmed.find('@') else {
        return false;
    };
    let after_at = &trimmed[at + 1..];
    after_at.contains(':') && !after_at.starts_with('/')
}

/// Whether `url` uses HTTP(S) transport.
pub fn is_https_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

/// Redact a password embedded in a URL (`scheme://user:pass@host` and
/// credential-as-username `https://token@host`). SSH user names and
/// plain local paths pass through untouched.
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let authority_end = rest
        .find(|c| ['/', '?', '#'].contains(&c))
        .unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    let Some(at) = authority.rfind('@') else {
        return url.to_string();
    };
    let userinfo = &authority[..at];
    let host = &authority[at..];
    let scheme_lower = scheme.to_ascii_lowercase();
    let redacted_userinfo = match userinfo.split_once(':') {
        Some((user, _pass)) => format!("{user}:***"),
        None => {
            if scheme_lower == "http" || scheme_lower == "https" {
                // A bare userinfo on HTTP(S) is a token used as the
                // user name; treat it as a secret.
                "***".to_string()
            } else {
                userinfo.to_string()
            }
        }
    };
    format!("{scheme}://{redacted_userinfo}{host}{tail}")
}

/// Redact every URL password in free-form `text` (error messages,
/// logs) and scrub any literal `secrets` that appear verbatim.
pub fn redact_text(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "***");
        }
    }
    let mut result = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(pos) = rest.find("://") {
        let (before, from_scheme) = rest.split_at(pos);
        result.push_str(before);
        // The URL token runs until whitespace or a common delimiter.
        let token_len = from_scheme
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']')
            })
            .unwrap_or(from_scheme.len());
        let (token, after) = from_scheme.split_at(token_len);
        result.push_str(&redact_url(token));
        rest = after;
        if rest.is_empty() {
            return result;
        }
    }
    result.push_str(rest);
    result
}

/// Extract `(host, user)` from a remote URL for display. Passwords are
/// never included; local paths yield `(None, None)`.
pub fn parse_remote_host_user(url: &str) -> (Option<String>, Option<String>) {
    let trimmed = url.trim();
    if let Some((_scheme, rest)) = trimmed.split_once("://") {
        let authority_end = rest
            .find(|c| ['/', '?', '#'].contains(&c))
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((user, host)) => (Some(user), host),
            None => (None, authority),
        };
        let host = hostport
            .strip_prefix('[')
            .and_then(|h| h.split(']').next())
            .map(str::to_string)
            .or_else(|| {
                let end = hostport.find(':').unwrap_or(hostport.len());
                (!hostport[..end].is_empty()).then(|| hostport[..end].to_string())
            });
        let user = userinfo.and_then(|info| {
            let name = info.split(':').next().unwrap_or("");
            (!name.is_empty()).then(|| name.to_string())
        });
        return (host, user);
    }
    if is_ssh_url(trimmed)
        && let Some((user, hostpath)) = trimmed.split_once('@')
        && let Some((host, _path)) = hostpath.split_once(':')
    {
        return (
            (!host.is_empty()).then(|| host.to_string()),
            (!user.is_empty()).then(|| user.to_string()),
        );
    }
    (None, None)
}

// ---------------------------------------------------------------------------
// Credential selection (pure)
// ---------------------------------------------------------------------------

/// One step of the credential resolution order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialKind {
    /// SSH agent / libgit2 default keys (`ssh-agent`).
    SshAgentOrDefault,
    /// The configured `credential.helper`, invoked via libgit2.
    CredentialHelper,
    /// A per-remote SSH private key path.
    SshKey(PathBuf),
    /// Interactive username/password collected by the UI beforehand.
    InteractivePassword,
}

/// Ordered credential attempts for `url`.
///
/// Resolution order (per product spec): SSH agent/default keys first,
/// then the configured credential helper, then a per-remote SSH key
/// path, then the interactive prompt credentials. Pure and unit
/// tested; the libgit2 callback walks this list and uses the first
/// kind the transport actually allows.
pub fn credential_attempt_order(
    url: &str,
    has_credential_helper: bool,
    pref_ssh_key: Option<&Path>,
    has_session_secret: bool,
) -> Vec<CredentialKind> {
    let mut order = Vec::new();
    let ssh = is_ssh_url(url);
    if ssh {
        order.push(CredentialKind::SshAgentOrDefault);
    }
    if has_credential_helper && !ssh {
        order.push(CredentialKind::CredentialHelper);
    }
    if ssh && let Some(key) = pref_ssh_key {
        order.push(CredentialKind::SshKey(key.to_path_buf()));
    }
    if has_session_secret {
        order.push(CredentialKind::InteractivePassword);
    }
    order
}

/// Display label for the auth kind of a remote URL/settings pair.
pub fn auth_kind_label(
    url: &str,
    has_credential_helper: bool,
    pref: Option<&RemoteCredentialPreference>,
) -> &'static str {
    if let Some(pref) = pref {
        return match pref.auth_kind.as_str() {
            "ssh-key" => "SSH key",
            "credential-helper" => "Credential helper",
            "password" => "Password (session)",
            "ssh-agent" => "SSH agent",
            _ => "None saved",
        };
    }
    if is_ssh_url(url) {
        "SSH agent / default keys"
    } else if has_credential_helper {
        "Credential helper"
    } else if is_https_url(url) {
        "Password prompt"
    } else {
        "No authentication needed"
    }
}

// ---------------------------------------------------------------------------
// Repository reads (local only)
// ---------------------------------------------------------------------------

fn open_repo(repo_path: &Path) -> Result<Repository> {
    Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))
}

/// Load the configured git identity (`user.name` / `user.email`).
pub fn load_identity(repo_path: &Path) -> Result<GitIdentity> {
    let repo = open_repo(repo_path)?;
    Ok(GitIdentity {
        name: crate::git::config_string(&repo, "user.name"),
        email: crate::git::config_string(&repo, "user.email"),
    })
}

/// Validate and normalize an identity preset for storage: both fields
/// are trimmed and must be non-empty and free of whitespace/control
/// characters (the name may contain internal spaces). An email
/// containing `@` must have text on both sides; git itself accepts
/// addresses without one, so none is required. Pure and unit tested.
pub fn validate_identity(name: &str, email: &str) -> Result<(String, String)> {
    let name = name.trim();
    if name.is_empty() {
        return Err(anyhow::anyhow!("name must not be empty"));
    }
    if name.chars().any(char::is_control) {
        return Err(anyhow::anyhow!("name must not contain control characters"));
    }
    let email = email.trim();
    if email.is_empty() {
        return Err(anyhow::anyhow!("email must not be empty"));
    }
    if email.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(anyhow::anyhow!(
            "email must not contain whitespace or control characters"
        ));
    }
    if let Some((local, domain)) = email.split_once('@')
        && (local.is_empty() || domain.is_empty())
    {
        return Err(anyhow::anyhow!("email must have text on both sides of '@'"));
    }
    Ok((name.to_string(), email.to_string()))
}

/// Write `user.name` / `user.email` to the repository's local config
/// and return the identity as stored. Only the current repository is
/// touched; global configuration is never modified.
pub fn set_identity(repo_path: &Path, name: &str, email: &str) -> Result<GitIdentity> {
    let (name, email) = validate_identity(name, email)?;
    let repo = open_repo(repo_path)?;
    let mut config = repo
        .config()
        .context("failed to open repository configuration")?;
    config
        .set_str("user.name", &name)
        .context("failed to save user.name")?;
    config
        .set_str("user.email", &email)
        .context("failed to save user.email")?;
    Ok(GitIdentity {
        name: Some(name),
        email: Some(email),
    })
}

/// Whether a non-empty `credential.helper` is configured.
pub fn has_credential_helper(repo_path: &Path) -> bool {
    let Ok(repo) = open_repo(repo_path) else {
        return false;
    };
    crate::git::config_string(&repo, "credential.helper")
        .is_some_and(|value| !value.trim().is_empty())
}

/// List all configured remotes, sorted by name.
pub fn list_remotes(repo_path: &Path) -> Result<Vec<RemoteInfo>> {
    let repo = open_repo(repo_path)?;
    let names = repo.remotes().context("failed to list remotes")?;
    let mut remotes = Vec::new();
    for name in names.iter().filter_map(|entry| entry.ok().flatten()) {
        let name = name.to_string();
        if let Ok(remote) = repo.find_remote(&name) {
            remotes.push(RemoteInfo {
                name,
                url: remote.url().ok().map(str::to_string),
                push_url: remote.pushurl().ok().flatten().map(str::to_string),
            });
        }
    }
    remotes.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(remotes)
}

/// Default remote selection: `origin` when present, else the first
/// remote (list order), else `None`. Pure helper for the UI/snapshot.
pub fn default_remote_name(remotes: &[RemoteInfo]) -> Option<String> {
    if remotes.iter().any(|remote| remote.name == "origin") {
        return Some("origin".to_string());
    }
    remotes.first().map(|remote| remote.name.clone())
}

/// Effective remote for a snapshot: the user selection when it still
/// exists, otherwise the default.
pub fn effective_remote_name(remotes: &[RemoteInfo], selected: Option<&str>) -> Option<String> {
    if let Some(selected) = selected
        && remotes.iter().any(|remote| remote.name == selected)
    {
        return Some(selected.to_string());
    }
    default_remote_name(remotes)
}

/// Upstream tracking configured for a branch in local git config
/// (`branch.<name>.remote` + `branch.<name>.merge`): the remote a
/// plain pull from, and push to, that branch uses by default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchUpstream {
    pub remote_name: String,
    pub remote_branch: String,
}

/// Read the configured upstream for `branch` from an opened repository.
/// Returns `None` when no upstream is configured, when it tracks a
/// local branch (`branch.<name>.remote = "."`), when the merge ref is
/// not a branch, or when the remote no longer exists.
fn branch_upstream_in_repo(repo: &Repository, branch: &str) -> Option<BranchUpstream> {
    let remote_name = crate::git::config_string(repo, &format!("branch.{branch}.remote"))?;
    let remote_name = remote_name.trim();
    if remote_name.is_empty() || remote_name == "." {
        return None;
    }
    let merge = crate::git::config_string(repo, &format!("branch.{branch}.merge"))?;
    let remote_branch = merge.trim().strip_prefix("refs/heads/")?;
    if remote_branch.is_empty() || repo.find_remote(remote_name).is_err() {
        return None;
    }
    Some(BranchUpstream {
        remote_name: remote_name.to_string(),
        remote_branch: remote_branch.to_string(),
    })
}

/// The configured upstream of the current branch, if any. Detached or
/// unborn HEAD has no upstream.
pub fn branch_upstream(repo_path: &Path) -> Result<Option<BranchUpstream>> {
    let repo = open_repo(repo_path)?;
    if repo.head_detached().unwrap_or(false) {
        return Ok(None);
    }
    let Some(branch) = repo
        .head()
        .ok()
        .and_then(|head| head.shorthand().ok().map(str::to_string))
    else {
        return Ok(None);
    };
    Ok(branch_upstream_in_repo(&repo, &branch))
}

/// Effective remote for a snapshot, upstream-aware: an explicit user
/// selection wins, then the current branch's configured upstream
/// remote (when it still exists), then the plain default.
pub fn effective_remote_name_with_upstream(
    remotes: &[RemoteInfo],
    selected: Option<&str>,
    upstream: Option<&BranchUpstream>,
) -> Option<String> {
    if let Some(selected) = selected
        && remotes.iter().any(|remote| remote.name == selected)
    {
        return Some(selected.to_string());
    }
    if let Some(upstream) = upstream
        && remotes
            .iter()
            .any(|remote| remote.name == upstream.remote_name)
    {
        return Some(upstream.remote_name.clone());
    }
    default_remote_name(remotes)
}

/// The remote-tracking branch name to compare/pull/push against for
/// `remote_name`: the configured upstream's merge branch when this
/// remote is the branch's upstream remote, else the branch's own name
/// (pushing to a manually selected remote keeps the same-name rule).
fn tracked_remote_branch(repo: &Repository, remote_name: &str, branch: &str) -> String {
    match branch_upstream_in_repo(repo, branch) {
        Some(upstream) if upstream.remote_name == remote_name => upstream.remote_branch,
        _ => branch.to_string(),
    }
}

fn commit_row(repo: &Repository, oid: git2::Oid) -> Option<SyncCommit> {
    let commit = repo.find_commit(oid).ok()?;
    let oid_string = oid.to_string();
    Some(SyncCommit {
        short_id: short_id(&oid_string),
        subject: commit.summary().ok().flatten().unwrap_or("").to_string(),
        oid: oid_string,
    })
}

/// Commits reachable from `tip` but not from `hide` (when given):
/// `(capped rows, exact total)`. Walks stop at `MAX_SYNC_WALK`.
fn collect_lane(
    repo: &Repository,
    tip: git2::Oid,
    hide: Option<git2::Oid>,
) -> Result<(Vec<SyncCommit>, usize)> {
    let mut walk = repo.revwalk().context("failed to start revwalk")?;
    walk.set_sorting(Sort::TOPOLOGICAL)
        .context("failed to configure revwalk")?;
    walk.push(tip)
        .with_context(|| format!("failed to walk from {tip}"))?;
    if let Some(base) = hide {
        walk.hide(base)
            .with_context(|| format!("failed to hide merge base {base}"))?;
    }
    let mut rows = Vec::new();
    let mut total = 0usize;
    for oid in walk {
        let Ok(oid) = oid else { break };
        total = total.saturating_add(1);
        if rows.len() < SYNC_LIST_CAP
            && let Some(row) = commit_row(repo, oid)
        {
            rows.push(row);
        }
        if total >= MAX_SYNC_WALK {
            break;
        }
    }
    Ok((rows, total))
}

/// Compute the sync graph of the current branch versus its tracked
/// remote branch on `remote_name` (the configured upstream's merge
/// branch when that remote is the upstream remote, else the local
/// branch name) from local refs only.
pub fn sync_graph(repo_path: &Path, remote_name: Option<&str>) -> Result<SyncGraph> {
    let repo = open_repo(repo_path)?;
    let remotes = list_remotes(repo_path).unwrap_or_default();
    if remotes.is_empty() {
        return Ok(SyncGraph::empty(SyncStateKind::NoRemotes));
    }
    let Some(remote_name) = remote_name else {
        return Ok(SyncGraph::empty(SyncStateKind::NoRemoteBranch));
    };
    let mut graph = SyncGraph::empty(SyncStateKind::NoRemoteBranch);
    graph.remote_name = Some(remote_name.to_string());

    // HEAD shape: detached / unborn / branch.
    let head = match repo.head() {
        Ok(head) => head,
        Err(_) => {
            graph.state = SyncStateKind::Unborn;
            return Ok(graph);
        }
    };
    let Some(local_oid) = head.target() else {
        graph.state = SyncStateKind::Unborn;
        graph.local_branch = head.shorthand().ok().map(str::to_string);
        return Ok(graph);
    };
    graph.local_oid = Some(local_oid.to_string());
    if repo.head_detached().unwrap_or(false) {
        graph.state = SyncStateKind::Detached;
        return Ok(graph);
    }
    let Some(branch) = head.shorthand().ok().map(str::to_string) else {
        graph.state = SyncStateKind::Detached;
        return Ok(graph);
    };
    graph.local_branch = Some(branch.clone());
    let remote_branch = tracked_remote_branch(&repo, remote_name, &branch);
    let remote_ref = format!("refs/remotes/{remote_name}/{remote_branch}");
    graph.remote_ref = Some(remote_ref.clone());
    let remote_oid = repo
        .find_reference(&remote_ref)
        .ok()
        .and_then(|reference| reference.target());
    let Some(remote_oid) = remote_oid else {
        return Ok(graph);
    };
    graph.remote_oid = Some(remote_oid.to_string());

    if local_oid == remote_oid {
        graph.merge_base = commit_row(&repo, local_oid);
        graph.state = SyncStateKind::UpToDate;
        return Ok(graph);
    }
    let merge_base = repo.merge_base(local_oid, remote_oid).ok();
    graph.merge_base = merge_base.and_then(|oid| commit_row(&repo, oid));
    let (local_only, ahead) = collect_lane(&repo, local_oid, merge_base)?;
    let (remote_only, behind) = collect_lane(&repo, remote_oid, merge_base)?;
    graph.local_only = local_only;
    graph.remote_only = remote_only;
    graph.ahead = ahead;
    graph.behind = behind;
    graph.state = match (ahead > 0, behind > 0) {
        (true, true) => SyncStateKind::Diverged,
        (true, false) => SyncStateKind::Ahead,
        (false, true) => SyncStateKind::Behind,
        (false, false) => SyncStateKind::UpToDate,
    };
    Ok(graph)
}

/// Load the full Remote snapshot without touching the network.
pub fn remote_snapshot(repo_path: &Path, selected: Option<&str>) -> Result<RemoteSnapshot> {
    let remotes = list_remotes(repo_path)?;
    let upstream = branch_upstream(repo_path).unwrap_or_default();
    let effective = effective_remote_name_with_upstream(&remotes, selected, upstream.as_ref());
    let sync = sync_graph(repo_path, effective.as_deref())?;
    Ok(RemoteSnapshot {
        remotes,
        effective_remote: effective,
        sync,
        identity: load_identity(repo_path).unwrap_or_default(),
        has_credential_helper: has_credential_helper(repo_path),
    })
}

// ---------------------------------------------------------------------------
// Remote editing (local config writes)
// ---------------------------------------------------------------------------

fn validate_remote_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(anyhow::anyhow!("remote name is empty"));
    }
    if !git2::Remote::is_valid_name(trimmed) {
        return Err(anyhow::anyhow!(
            "remote name \"{trimmed}\" is not a valid git remote name"
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_remote_url(url: &str) -> Result<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(anyhow::anyhow!("remote URL is empty"));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(anyhow::anyhow!(
            "remote URL must not contain whitespace or control characters"
        ));
    }
    Ok(trimmed.to_string())
}

fn remote_info(repo: &Repository, name: &str) -> Result<RemoteInfo> {
    let remote = repo
        .find_remote(name)
        .with_context(|| format!("remote \"{name}\" not found"))?;
    Ok(RemoteInfo {
        name: name.to_string(),
        url: remote.url().ok().map(str::to_string),
        push_url: remote.pushurl().ok().flatten().map(str::to_string),
    })
}

/// Add a remote with a fetch URL and an optional separate push URL.
pub fn add_remote(
    repo_path: &Path,
    name: &str,
    url: &str,
    push_url: Option<&str>,
) -> Result<RemoteInfo> {
    let name = validate_remote_name(name)?;
    let url = validate_remote_url(url)?;
    let repo = open_repo(repo_path)?;
    if repo.find_remote(&name).is_ok() {
        return Err(anyhow::anyhow!("a remote named \"{name}\" already exists"));
    }
    repo.remote(&name, &url)
        .with_context(|| format!("failed to add remote \"{name}\""))?;
    if let Some(push_url) = push_url.map(str::trim).filter(|u| !u.is_empty()) {
        let push_url = validate_remote_url(push_url)?;
        repo.remote_set_pushurl(&name, Some(&push_url))
            .with_context(|| format!("failed to set push URL for remote \"{name}\""))?;
    }
    remote_info(&repo, &name)
}

/// Update a remote's URLs, optionally renaming it. Renaming updates
/// branch upstream configuration through libgit2.
pub fn update_remote(
    repo_path: &Path,
    old_name: &str,
    new_name: Option<&str>,
    url: &str,
    push_url: Option<&str>,
) -> Result<RemoteInfo> {
    let old_name = validate_remote_name(old_name)?;
    let url = validate_remote_url(url)?;
    let repo = open_repo(repo_path)?;
    if repo.find_remote(&old_name).is_err() {
        return Err(anyhow::anyhow!("remote \"{old_name}\" not found"));
    }
    let mut final_name = old_name.clone();
    if let Some(new_name) = new_name
        .map(str::trim)
        .filter(|n| !n.is_empty() && *n != old_name)
    {
        let new_name = validate_remote_name(new_name)?;
        if repo.find_remote(&new_name).is_ok() {
            return Err(anyhow::anyhow!(
                "a remote named \"{new_name}\" already exists"
            ));
        }
        repo.remote_rename(&old_name, &new_name)
            .with_context(|| format!("failed to rename remote \"{old_name}\" to \"{new_name}\""))?;
        final_name = new_name;
    }
    repo.remote_set_url(&final_name, &url)
        .with_context(|| format!("failed to update URL for remote \"{final_name}\""))?;
    let push = push_url.map(str::trim).filter(|u| !u.is_empty());
    let push_validated = match push {
        Some(value) => Some(validate_remote_url(value)?),
        None => None,
    };
    repo.remote_set_pushurl(&final_name, push_validated.as_deref())
        .with_context(|| format!("failed to update push URL for remote \"{final_name}\""))?;
    remote_info(&repo, &final_name)
}

/// Rename a remote (convenience over [`update_remote`] URL handling:
/// URLs are read back from the renamed remote).
pub fn rename_remote(repo_path: &Path, old_name: &str, new_name: &str) -> Result<RemoteInfo> {
    let info = remote_info(&open_repo(repo_path)?, old_name)?;
    update_remote(
        repo_path,
        old_name,
        Some(new_name),
        info.url.as_deref().unwrap_or(""),
        info.push_url.as_deref(),
    )
}

/// Remove a remote, its configuration and its remote-tracking refs.
pub fn remove_remote(repo_path: &Path, name: &str) -> Result<()> {
    let name = validate_remote_name(name)?;
    let repo = open_repo(repo_path)?;
    if repo.find_remote(&name).is_err() {
        return Err(anyhow::anyhow!("remote \"{name}\" not found"));
    }
    repo.remote_delete(&name)
        .with_context(|| format!("failed to remove remote \"{name}\""))?;
    // Drop any leftover remote-tracking references for this remote.
    let prefix = format!("refs/remotes/{name}/");
    let mut stale: Vec<String> = Vec::new();
    if let Ok(references) = repo.references_glob(&prefix) {
        for reference in references.flatten() {
            if let Ok(refname) = reference.name() {
                stale.push(refname.to_string());
            }
        }
    }
    for refname in stale {
        if let Ok(mut reference) = repo.find_reference(&refname) {
            let _ = reference.delete();
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Transport: callbacks, fetch, pull, push
// ---------------------------------------------------------------------------

fn resolve_username(
    from_url: Option<&str>,
    session: &SessionCredential,
    pref: Option<&RemoteCredentialPreference>,
) -> Option<String> {
    from_url
        .map(str::to_string)
        .filter(|u| !u.is_empty())
        .or_else(|| session.username.clone())
        .or_else(|| pref.and_then(|p| p.username.clone()))
}

/// Parse a Git boolean config value. A key without a value means true;
/// `None` is returned for unrecognized text so callers can keep the safe
/// default instead of guessing.
fn parse_config_bool(value: Option<&str>) -> Option<bool> {
    let Some(value) = value else {
        return Some(true);
    };
    let trimmed = value.trim();
    if let Ok(number) = trimmed.parse::<i64>() {
        return Some(number != 0);
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => Some(true),
        "false" | "no" | "off" | "" => Some(false),
        _ => None,
    }
}

/// Extract the URL pattern from a normalized URL-scoped
/// `http.<url>.sslVerify` config key, if the key has that shape.
fn scoped_ssl_verify_url(key: &str) -> Option<&str> {
    let (section, rest) = key.split_once('.')?;
    if !section.eq_ignore_ascii_case("http") {
        return None;
    }
    let (pattern, variable) = rest.rsplit_once('.')?;
    if !variable.eq_ignore_ascii_case("sslverify") || pattern.is_empty() {
        return None;
    }
    Some(pattern)
}

/// Parsed HTTP(S) URL components used for Git-style URL matching.
struct ParsedHttpUrl<'a> {
    scheme: String,
    user: Option<&'a str>,
    host: String,
    port: u16,
    path: &'a str,
}

fn default_http_port(scheme: &str) -> u16 {
    if scheme == "https" { 443 } else { 80 }
}

fn parse_http_url(url: &str) -> Option<ParsedHttpUrl<'_>> {
    let trimmed = url.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
    let path = &tail[..path_end];
    let path = if path.is_empty() { "/" } else { path };
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((userinfo, hostport)) => (Some(userinfo), hostport),
        None => (None, authority),
    };
    let user = userinfo
        .and_then(|info| info.split(':').next())
        .filter(|user| !user.is_empty());
    let (host, port_text) = if let Some(after_bracket) = hostport.strip_prefix('[') {
        let end = after_bracket.find(']')?;
        let host = &after_bracket[..end];
        let remainder = &after_bracket[end + 1..];
        let port = remainder.strip_prefix(':');
        (host, port)
    } else {
        match hostport.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (hostport, None),
        }
    };
    if host.is_empty() {
        return None;
    }
    let port = match port_text {
        Some(port) if !port.is_empty() => port.parse::<u16>().ok()?,
        _ => default_http_port(&scheme),
    };
    Some(ParsedHttpUrl {
        scheme,
        user,
        host: host.to_ascii_lowercase(),
        port,
        path,
    })
}

/// Git-style URL match specificity: `Some(path_len)` when `pattern`
/// matches `url`, `None` otherwise. Scheme, user, host and effective
/// port must match; the path is a prefix on a path-component boundary.
fn url_match_specificity(pattern: &str, url: &str) -> Option<usize> {
    let pattern = parse_http_url(pattern)?;
    let target = parse_http_url(url)?;
    if pattern.scheme != target.scheme
        || pattern.user != target.user
        || pattern.host != target.host
        || pattern.port != target.port
    {
        return None;
    }
    let prefix = pattern.path.trim_end_matches('/');
    let target_path = target.path.trim_end_matches('/');
    let path_matches = prefix.is_empty()
        || target_path == prefix
        || target_path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'));
    if !path_matches {
        return None;
    }
    Some(pattern.path.len())
}

/// Whether TLS certificate verification is enabled for `url` according
/// to the effective Git config. The plain `http.sslVerify` value is used
/// unless a URL-scoped `http.<url>.sslVerify` matches, in which case the
/// longest matching URL path wins. Absent or invalid values keep
/// verification enabled.
fn ssl_verify_enabled(config: &git2::Config, url: &str) -> bool {
    let mut best: Option<(usize, bool)> = None;
    if let Ok(mut entries) = config.entries(None) {
        while let Some(entry) = entries.next() {
            let Ok(entry) = entry else { continue };
            let Ok(name) = entry.name() else { continue };
            let Some(pattern) = scoped_ssl_verify_url(name) else {
                continue;
            };
            let Some(specificity) = url_match_specificity(pattern, url) else {
                continue;
            };
            let value = if entry.has_value() {
                match entry.value() {
                    Ok(value) => Some(value),
                    Err(_) => continue,
                }
            } else {
                None
            };
            let verify = parse_config_bool(value).unwrap_or(true);
            if best.is_none_or(|(best_len, _)| specificity > best_len) {
                best = Some((specificity, verify));
            }
        }
    }
    if let Some((_, verify)) = best {
        return verify;
    }
    config.get_bool("http.sslVerify").unwrap_or(true)
}

/// Host whose invalid X.509 certificate may be accepted for `url` because
/// the user disabled `http.sslVerify` for it. `None` leaves verification
/// to libgit2.
fn tls_bypass_host(config: &git2::Config, url: &str) -> Option<String> {
    if !url.trim().to_ascii_lowercase().starts_with("https://") || ssl_verify_enabled(config, url) {
        return None;
    }
    parse_remote_host_user(url)
        .0
        .map(|host| {
            host.trim_matches(|c| c == '[' || c == ']')
                .to_ascii_lowercase()
        })
        .filter(|host| !host.is_empty())
}

/// Resolve the TLS bypass host for a remote URL from the repository's
/// effective Git config.
fn tls_bypass_host_for_remote(repo: &Repository, url: &str) -> Option<String> {
    let config = repo.config().ok()?;
    tls_bypass_host(&config, url)
}

/// Build libgit2 remote callbacks implementing the credential
/// resolution order. Runs on the background thread; it only ever
/// reads the pre-collected session credentials, plus `credential.helper`
/// via libgit2. `tls_bypass_host` is `Some(host)` only when the user's
/// Git config explicitly disabled `http.sslVerify` for that HTTPS host;
/// the callback then accepts X.509 certificates for that host and passes
/// everything else through to libgit2's built-in verification.
fn build_callbacks(
    repo_path: PathBuf,
    session: Option<SessionCredential>,
    pref: Option<RemoteCredentialPreference>,
    auth_flag: Arc<AtomicBool>,
    tls_bypass_host: Option<String>,
) -> RemoteCallbacks<'static> {
    let mut callbacks = RemoteCallbacks::new();
    callbacks.certificate_check(move |cert, hostname| {
        if let Some(expected) = tls_bypass_host.as_deref()
            && cert.as_x509().is_some()
            && hostname.eq_ignore_ascii_case(expected)
        {
            return Ok(CertificateCheckStatus::CertificateOk);
        }
        Ok(CertificateCheckStatus::CertificatePassthrough)
    });
    callbacks.credentials(move |url, username_from_url, allowed| {
        let session = session.clone().unwrap_or(SessionCredential {
            username: None,
            password: None,
            ssh_key_path: None,
        });
        let has_helper = has_credential_helper(&repo_path);
        let pref_key = pref
            .as_ref()
            .and_then(|p| p.ssh_key_path.clone())
            .filter(|k| !k.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| session.ssh_key_path.clone());
        let has_secret = session.password.as_ref().is_some_and(|p| !p.is_empty());
        for kind in credential_attempt_order(url, has_helper, pref_key.as_deref(), has_secret) {
            match kind {
                CredentialKind::SshAgentOrDefault => {
                    if allowed.is_ssh_key()
                        && let Some(user) =
                            resolve_username(username_from_url, &session, pref.as_ref())
                        && let Ok(cred) = Cred::ssh_key_from_agent(&user)
                    {
                        return Ok(cred);
                    }
                    if allowed.is_default()
                        && let Ok(cred) = Cred::default()
                    {
                        return Ok(cred);
                    }
                }
                CredentialKind::CredentialHelper => {
                    if allowed.is_user_pass_plaintext()
                        && let Ok(repo) = Repository::open(&repo_path)
                        && let Ok(config) = repo.config()
                        && let Ok(cred) = Cred::credential_helper(&config, url, username_from_url)
                    {
                        return Ok(cred);
                    }
                }
                CredentialKind::SshKey(key_path) => {
                    if allowed.is_ssh_key()
                        && let Some(user) =
                            resolve_username(username_from_url, &session, pref.as_ref())
                        && let Ok(cred) = Cred::ssh_key(
                            &user,
                            None,
                            &key_path,
                            session.password.as_deref().filter(|p| !p.is_empty()),
                        )
                    {
                        return Ok(cred);
                    }
                }
                CredentialKind::InteractivePassword => {
                    if allowed.is_user_pass_plaintext()
                        && let Some(password) =
                            session.password.as_deref().filter(|p| !p.is_empty())
                        && let Some(user) =
                            resolve_username(username_from_url, &session, pref.as_ref())
                        && let Ok(cred) = Cred::userpass_plaintext(&user, password)
                    {
                        return Ok(cred);
                    }
                }
            }
        }
        auth_flag.store(true, Ordering::SeqCst);
        Err(git2::Error::from_str("authentication required"))
    });
    callbacks
}

fn transport_error(
    err: git2::Error,
    auth_flag: &AtomicBool,
    context: String,
    secrets: &[&str],
) -> anyhow::Error {
    let message = redact_text(&format!("{context}: {}", err.message()), secrets);
    if auth_flag.load(Ordering::SeqCst)
        || err.code() == git2::ErrorCode::Auth
        || err.message().to_ascii_lowercase().contains("auth")
    {
        auth_required(message)
    } else {
        anyhow::anyhow!(message)
    }
}

fn secrets_of(session: &Option<SessionCredential>) -> Vec<String> {
    session
        .as_ref()
        .and_then(|s| s.password.clone())
        .filter(|p| !p.is_empty())
        .into_iter()
        .collect()
}

/// Fetch `remote_name` (all configured refspecs) with the given
/// session credentials / saved preferences.
pub fn fetch_remote(
    repo_path: &Path,
    remote_name: &str,
    session: Option<SessionCredential>,
    pref: Option<RemoteCredentialPreference>,
) -> Result<()> {
    let secrets = secrets_of(&session);
    let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let repo = open_repo(repo_path)?;
    let mut remote = repo
        .find_remote(remote_name)
        .with_context(|| format!("remote \"{remote_name}\" not found"))?;
    let fetch_url = remote.url().ok().map(str::to_string);
    let bypass_host = fetch_url
        .as_deref()
        .and_then(|url| tls_bypass_host_for_remote(&repo, url));
    let auth_flag = Arc::new(AtomicBool::new(false));
    let callbacks = build_callbacks(
        repo_path.to_path_buf(),
        session,
        pref,
        Arc::clone(&auth_flag),
        bypass_host,
    );
    let mut options = FetchOptions::new();
    options.remote_callbacks(callbacks);
    let specs: [&str; 0] = [];
    remote
        .fetch(&specs, Some(&mut options), None)
        .map_err(|err| {
            transport_error(
                err,
                &auth_flag,
                format!("fetch from \"{remote_name}\" failed"),
                &secret_refs,
            )
        })?;
    Ok(())
}

fn current_branch(repo: &Repository) -> Result<(String, git2::Oid)> {
    let head = repo
        .head()
        .context("failed to read HEAD (repository has no commits yet)")?;
    if repo.head_detached().unwrap_or(false) {
        return Err(anyhow::anyhow!(
            "operation refused: HEAD is detached; switch to a branch first"
        ));
    }
    let Some(oid) = head.target() else {
        return Err(anyhow::anyhow!(
            "operation refused: HEAD is unborn (no commits yet)"
        ));
    };
    let Some(branch) = head.shorthand().ok().map(str::to_string) else {
        return Err(anyhow::anyhow!(
            "operation refused: HEAD is not attached to a branch"
        ));
    };
    Ok((branch, oid))
}

fn remote_branch_ref(remote_name: &str, branch: &str) -> String {
    format!("refs/remotes/{remote_name}/{branch}")
}

fn local_signature(repo: &Repository) -> Result<git2::Signature<'static>> {
    match repo.signature() {
        Ok(signature) => {
            let name = signature.name().unwrap_or("FGCommit User").to_string();
            let email = signature
                .email()
                .unwrap_or("fgcommit@localhost")
                .to_string();
            let when = signature.when();
            git2::Signature::new(&name, &email, &when).context("failed to build commit signature")
        }
        Err(_) => git2::Signature::now("FGCommit User", "fgcommit@localhost")
            .context("failed to build commit signature"),
    }
}

/// Pull guards: refuse on detached/unborn HEAD, on a merge/rebase (or
/// similar) already in progress, and on dirty tracked files. Untracked
/// files do not block a pull.
pub fn check_pull_allowed(repo_path: &Path) -> Result<(String, git2::Oid)> {
    let repo = open_repo(repo_path)?;
    let info = crate::git::repository::load_repo_info(repo_path)
        .context("failed to inspect repository state before pull")?;
    if info.state != crate::git::repository::RepoStateKind::Clean {
        return Err(anyhow::anyhow!(
            "pull refused: a {} is already in progress; finish or abort it first",
            info.state.label()
        ));
    }
    let (branch, oid) = current_branch(&repo)?;
    let files = crate::git::load_status(repo_path)
        .context("failed to read working tree status before pull")?;
    let dirty: Vec<String> = files
        .iter()
        .filter(|f| f.kind != crate::git::FileChangeKind::Untracked)
        .take(5)
        .map(|f| f.path.display().to_string())
        .collect();
    if !dirty.is_empty() {
        return Err(anyhow::anyhow!(
            "pull refused: tracked files have uncommitted changes ({}); commit or stash them first",
            dirty.join(", ")
        ));
    }
    Ok((branch, oid))
}

/// Refuse a pull whose checkout would overwrite untracked worktree
/// files: every path added by `target` relative to `base` must not
/// already exist untracked on disk.
fn check_untracked_collisions(
    repo: &Repository,
    repo_path: &Path,
    base: git2::Oid,
    target: git2::Oid,
) -> Result<()> {
    let base_tree = repo
        .find_tree(base)
        .with_context(|| format!("failed to resolve tree {base}"))?;
    let target_tree = repo
        .find_tree(target)
        .with_context(|| format!("failed to resolve tree {target}"))?;
    let diff = repo
        .diff_tree_to_tree(Some(&base_tree), Some(&target_tree), None)
        .context("failed to compare trees for pull")?;
    let index = repo.index().context("failed to read index for pull")?;
    let mut collisions: Vec<String> = Vec::new();
    for delta in diff.deltas() {
        let Some(path) = delta.new_file().path() else {
            continue;
        };
        if delta.status() != git2::Delta::Added {
            continue;
        }
        if index.get_path(path, 0).is_some() {
            continue;
        }
        if repo_path.join(path).exists() {
            collisions.push(path.display().to_string());
        }
    }
    if !collisions.is_empty() {
        return Err(anyhow::anyhow!(
            "pull refused: untracked working tree files would be overwritten ({})",
            collisions.join(", ")
        ));
    }
    Ok(())
}

/// Fetch, then fast-forward when possible; on diverged history create
/// a merge commit. Refuses (before and after fetching) on a dirty
/// tracked worktree, detached/unborn HEAD, or an operation already in
/// progress. A conflicting merge creates no commit and changes nothing.
pub fn pull_remote(
    repo_path: &Path,
    remote_name: &str,
    session: Option<SessionCredential>,
    pref: Option<RemoteCredentialPreference>,
) -> Result<PullOutcome> {
    let secrets = secrets_of(&session);
    let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let _ = check_pull_allowed(repo_path)?;
    fetch_remote(repo_path, remote_name, session.clone(), pref.clone())
        .map_err(|err| anyhow::anyhow!(redact_text(&format!("{err:#}"), &secret_refs)))?;
    let (branch, local_oid) = check_pull_allowed(repo_path)?;
    let repo = open_repo(repo_path)?;
    let remote_branch = tracked_remote_branch(&repo, remote_name, &branch);
    let remote_short = format!("{remote_name}/{remote_branch}");
    let remote_ref_name = remote_branch_ref(remote_name, &remote_branch);
    let Some(remote_oid) = repo
        .find_reference(&remote_ref_name)
        .ok()
        .and_then(|reference| reference.target())
    else {
        return Err(anyhow::anyhow!(
            "pull refused: remote branch {remote_short} does not exist yet; push first to create it"
        ));
    };
    if local_oid == remote_oid {
        return Ok(PullOutcome {
            kind: PullOutcomeKind::UpToDate,
            message: format!("Already up to date with {remote_short}."),
            oid: Some(remote_oid.to_string()),
        });
    }
    let merge_base = repo
        .merge_base(local_oid, remote_oid)
        .context("failed to find merge base for pull")?;
    if merge_base == remote_oid {
        return Ok(PullOutcome {
            kind: PullOutcomeKind::AheadOnly,
            message: format!(
                "Already up to date; local branch {branch} is ahead of {remote_short}."
            ),
            oid: Some(local_oid.to_string()),
        });
    }
    let local_commit = repo
        .find_commit(local_oid)
        .with_context(|| format!("failed to resolve local commit {local_oid}"))?;
    let remote_commit = repo
        .find_commit(remote_oid)
        .with_context(|| format!("failed to resolve remote commit {remote_oid}"))?;
    if merge_base == local_oid {
        check_untracked_collisions(
            &repo,
            repo_path,
            local_commit.tree_id(),
            remote_commit.tree_id(),
        )?;
        // Fast-forward the branch ref, then check the new tree out.
        // Tracked files are clean (checked above), so a forced
        // checkout cannot lose tracked work; untracked collisions
        // were refused just above.
        let mut reference = repo
            .find_reference(&format!("refs/heads/{branch}"))
            .with_context(|| format!("failed to resolve local branch {branch}"))?;
        reference
            .set_target(remote_oid, "FGCommit pull: fast-forward")
            .context("failed to fast-forward local branch")?;
        let mut builder = CheckoutBuilder::new();
        builder.force();
        repo.checkout_head(Some(&mut builder))
            .context("failed to check out pulled commits")?;
        return Ok(PullOutcome {
            kind: PullOutcomeKind::FastForward,
            message: format!("Fast-forwarded {branch} to {remote_short}."),
            oid: Some(remote_oid.to_string()),
        });
    }
    // Diverged: in-core merge first; conflicts abort without touching
    // the worktree, index or HEAD.
    let mut index = repo
        .merge_commits(&local_commit, &remote_commit, None)
        .context("failed to merge remote changes")?;
    if index.has_conflicts() {
        return Err(anyhow::anyhow!(
            "pull merge stopped: {branch} and {remote_short} conflict. \
             No merge commit was created; resolve the conflict with a manual merge, then commit."
        ));
    }
    let tree_oid = index
        .write_tree_to(&repo)
        .context("failed to write merged tree")?;
    let tree = repo
        .find_tree(tree_oid)
        .context("failed to resolve merged tree")?;
    check_untracked_collisions(&repo, repo_path, local_commit.tree_id(), tree_oid)?;
    let signature = local_signature(&repo)?;
    let message = format!("Merge remote-tracking branch '{remote_short}' into {branch}");
    let merge_oid = repo
        .commit(
            Some(&format!("refs/heads/{branch}")),
            &signature,
            &signature,
            &message,
            &tree,
            &[&local_commit, &remote_commit],
        )
        .context("failed to create merge commit")?;
    let mut builder = CheckoutBuilder::new();
    builder.force();
    repo.checkout_head(Some(&mut builder))
        .context("failed to check out merge result")?;
    Ok(PullOutcome {
        kind: PullOutcomeKind::MergeCommit,
        message: format!("Merged {remote_short} into {branch}."),
        oid: Some(merge_oid.to_string()),
    })
}

/// Authoritative remote tip for `branch` on `remote_name`: asks the
/// remote (`git_remote_ls`) when connected, falling back to the local
/// remote-tracking ref. Used after a fetch for the force-push guard.
fn remote_tip(
    repo: &Repository,
    remote_name: &str,
    branch: &str,
    session: Option<&SessionCredential>,
    pref: Option<&RemoteCredentialPreference>,
    repo_path: &Path,
) -> Option<String> {
    if let Ok(mut remote) = repo.find_remote(remote_name) {
        let fetch_url = remote.url().ok().map(str::to_string);
        let bypass_host = fetch_url
            .as_deref()
            .and_then(|url| tls_bypass_host_for_remote(repo, url));
        let auth_flag = Arc::new(AtomicBool::new(false));
        let callbacks = build_callbacks(
            repo_path.to_path_buf(),
            session.cloned(),
            pref.cloned(),
            auth_flag,
            bypass_host,
        );
        if let Ok(mut connection) =
            remote.connect_auth(git2::Direction::Fetch, Some(callbacks), None)
        {
            let wanted = format!("refs/heads/{branch}");
            if let Ok(heads) = connection.remote().list() {
                for head in heads {
                    if head.name() == wanted {
                        return Some(head.oid().to_string());
                    }
                }
                return None;
            }
        }
    }
    repo.find_reference(&remote_branch_ref(remote_name, branch))
        .ok()
        .and_then(|reference| reference.target())
        .map(|oid| oid.to_string())
}

/// Lease-style force-push guard: the remote tip observed at confirm
/// time must still be the tip right before pushing. Pure and tested.
pub fn verify_force_push_guard(expected: Option<&str>, actual: Option<&str>) -> Result<()> {
    match (expected, actual) {
        (Some(expected), Some(actual)) if expected == actual => Ok(()),
        (None, None) => Ok(()),
        (Some(expected), Some(actual)) => Err(anyhow::anyhow!(
            "force push aborted: remote branch moved from {expected} to {actual} since confirmation"
        )),
        (Some(expected), None) => Err(anyhow::anyhow!(
            "force push aborted: remote branch {expected} no longer exists on the remote"
        )),
        (None, Some(actual)) => Err(anyhow::anyhow!(
            "force push aborted: remote branch appeared at {actual} since confirmation"
        )),
    }
}

/// Fetch first, then report the exact force-push refspec and the
/// current remote tip for the confirmation dialog.
pub fn prepare_force_push(
    repo_path: &Path,
    remote_name: &str,
    session: Option<SessionCredential>,
    pref: Option<RemoteCredentialPreference>,
) -> Result<ForcePushPlan> {
    fetch_remote(repo_path, remote_name, session.clone(), pref.clone())?;
    let repo = open_repo(repo_path)?;
    let (branch, local_oid) = current_branch(&repo)?;
    let remote_branch = tracked_remote_branch(&repo, remote_name, &branch);
    let tip = remote_tip(
        &repo,
        remote_name,
        &remote_branch,
        session.as_ref(),
        pref.as_ref(),
        repo_path,
    );
    Ok(ForcePushPlan {
        refspec: format!("+refs/heads/{branch}:refs/heads/{remote_branch}"),
        branch,
        remote_name: remote_name.to_string(),
        local_oid: local_oid.to_string(),
        remote_tip: tip,
    })
}

/// Push the current branch to `remote_name`.
///
/// `expected_remote_tip` is the force-push lease: `Some(Some(oid))`
/// (or `Some(None)` for "must not exist") requires the remote tip,
/// freshly fetched and listed, to still match; `None` skips the check
/// for a normal push. The destination branch is the configured
/// upstream's merge branch when `remote_name` is the branch's
/// upstream remote, else the local branch name. When the branch has
/// no upstream yet, one is set to `<remote>/<destination>` after a
/// successful push.
pub fn push_remote(
    repo_path: &Path,
    remote_name: &str,
    session: Option<SessionCredential>,
    pref: Option<RemoteCredentialPreference>,
    force: bool,
    expected_remote_tip: Option<Option<String>>,
) -> Result<PushOutcome> {
    let secrets = secrets_of(&session);
    let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let repo = open_repo(repo_path)?;
    let (branch, local_oid) = current_branch(&repo)?;
    let remote_branch = tracked_remote_branch(&repo, remote_name, &branch);
    let refspec = if force {
        format!("+refs/heads/{branch}:refs/heads/{remote_branch}")
    } else {
        format!("refs/heads/{branch}:refs/heads/{remote_branch}")
    };
    let mut remote_tip_before: Option<String> = None;
    if force {
        let Some(expected) = &expected_remote_tip else {
            return Err(anyhow::anyhow!(
                "force push refused: no confirmed remote tip was supplied"
            ));
        };
        fetch_remote(repo_path, remote_name, session.clone(), pref.clone())?;
        let repo = open_repo(repo_path)?;
        let actual = remote_tip(
            &repo,
            remote_name,
            &remote_branch,
            session.as_ref(),
            pref.as_ref(),
            repo_path,
        );
        verify_force_push_guard(expected.as_deref(), actual.as_deref())?;
        remote_tip_before = actual;
    }
    let mut remote = repo
        .find_remote(remote_name)
        .with_context(|| format!("remote \"{remote_name}\" not found"))?;
    let push_url = remote
        .pushurl()
        .ok()
        .flatten()
        .map(str::to_string)
        .or_else(|| remote.url().ok().map(str::to_string));
    let bypass_host = push_url
        .as_deref()
        .and_then(|url| tls_bypass_host_for_remote(&repo, url));
    let auth_flag = Arc::new(AtomicBool::new(false));
    let rejected: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let rejected_flag = Arc::clone(&rejected);
    let mut callbacks = build_callbacks(
        repo_path.to_path_buf(),
        session.clone(),
        pref.clone(),
        Arc::clone(&auth_flag),
        bypass_host,
    );
    callbacks.push_update_reference(move |refname, status| {
        if let Some(reason) = status
            && let Ok(mut slot) = rejected_flag.lock()
        {
            *slot = Some(format!("{refname}: {reason}"));
        }
        Ok(())
    });
    let mut options = PushOptions::new();
    options.remote_callbacks(callbacks);
    remote
        .push(&[refspec.as_str()], Some(&mut options))
        .map_err(|err| {
            let rejected_text = rejected.lock().ok().and_then(|slot| slot.clone());
            let mut error = transport_error(
                err,
                &auth_flag,
                format!("push to \"{remote_name}\" failed"),
                &secret_refs,
            );
            if let Some(rejected_text) = rejected_text {
                error = error.context(redact_text(&rejected_text, &secret_refs));
            }
            error
        })?;
    if let Ok(slot) = rejected.lock()
        && let Some(reason) = slot.as_ref()
    {
        return Err(anyhow::anyhow!(
            "push to \"{remote_name}\" was rejected: {}",
            redact_text(reason, &secret_refs)
        ));
    }
    // Record the pushed tip locally and set upstream when missing.
    let repo = open_repo(repo_path)?;
    let tracking_ref = remote_branch_ref(remote_name, &remote_branch);
    match repo.find_reference(&tracking_ref) {
        Ok(mut reference) => {
            let _ = reference.set_target(local_oid, "FGCommit push");
        }
        Err(_) => {
            let _ = repo.reference(&tracking_ref, local_oid, true, "FGCommit push");
        }
    }
    let mut set_upstream = false;
    if let Ok(mut local_branch) = repo.find_branch(&branch, BranchType::Local)
        && local_branch.upstream().is_err()
    {
        let upstream_name = format!("{remote_name}/{remote_branch}");
        local_branch
            .set_upstream(Some(&upstream_name))
            .with_context(|| format!("failed to set upstream {tracking_ref}"))?;
        set_upstream = true;
    }
    Ok(PushOutcome {
        refspec,
        branch,
        remote_name: remote_name.to_string(),
        remote_tip_before,
        set_upstream,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        BranchUpstream, CredentialKind, RemoteInfo, credential_attempt_order, default_remote_name,
        effective_remote_name, effective_remote_name_with_upstream, is_ssh_url, parse_config_bool,
        parse_remote_host_user, redact_text, redact_url, scoped_ssl_verify_url, ssl_verify_enabled,
        tls_bypass_host, url_match_specificity, verify_force_push_guard,
    };
    use std::path::Path;

    fn remote(name: &str) -> RemoteInfo {
        RemoteInfo {
            name: name.to_string(),
            url: Some(format!("https://example.com/{name}.git")),
            push_url: None,
        }
    }

    #[test]
    fn default_remote_prefers_remote_else_first() {
        assert_eq!(
            default_remote_name(&[remote("upstream"), remote("origin")]),
            Some("origin".to_string())
        );
        assert_eq!(
            default_remote_name(&[remote("upstream"), remote("fork")]),
            Some("upstream".to_string())
        );
        assert_eq!(default_remote_name(&[]), None);
        assert_eq!(
            effective_remote_name(&[remote("a"), remote("b")], Some("b")),
            Some("b".to_string())
        );
        assert_eq!(
            effective_remote_name(&[remote("a"), remote("b")], Some("gone")),
            Some("a".to_string())
        );
    }

    #[test]
    fn effective_remote_prefers_selection_then_upstream_then_default() {
        let remotes = vec![remote("origin"), remote("upstream")];
        let upstream = BranchUpstream {
            remote_name: "upstream".to_string(),
            remote_branch: "develop".to_string(),
        };
        // No manual selection: the configured upstream wins over `origin`.
        assert_eq!(
            effective_remote_name_with_upstream(&remotes, None, Some(&upstream)),
            Some("upstream".to_string())
        );
        // An explicit selection still wins over the upstream.
        assert_eq!(
            effective_remote_name_with_upstream(&remotes, Some("origin"), Some(&upstream)),
            Some("origin".to_string())
        );
        // A stale selection falls back to the upstream, not the default.
        assert_eq!(
            effective_remote_name_with_upstream(&remotes, Some("gone"), Some(&upstream)),
            Some("upstream".to_string())
        );
        // An upstream remote that no longer exists is ignored.
        let stale = BranchUpstream {
            remote_name: "gone".to_string(),
            remote_branch: "main".to_string(),
        };
        assert_eq!(
            effective_remote_name_with_upstream(&remotes, None, Some(&stale)),
            Some("origin".to_string())
        );
        assert_eq!(
            effective_remote_name_with_upstream(&remotes, None, None),
            Some("origin".to_string())
        );
    }

    #[test]
    fn credential_order_follows_spec() {
        let key = Path::new("/home/user/.ssh/id_ed25519");
        // SSH: agent/default first, then per-remote key, then prompt.
        let order = credential_attempt_order("git@github.com:user/repo.git", true, Some(key), true);
        assert_eq!(
            order,
            vec![
                CredentialKind::SshAgentOrDefault,
                CredentialKind::SshKey(key.to_path_buf()),
                CredentialKind::InteractivePassword,
            ]
        );
        // SSH URL form, key only.
        let order = credential_attempt_order("ssh://git@host/repo.git", false, Some(key), false);
        assert_eq!(
            order,
            vec![
                CredentialKind::SshAgentOrDefault,
                CredentialKind::SshKey(key.to_path_buf()),
            ]
        );
        // HTTPS with helper: helper before interactive prompt.
        let order = credential_attempt_order("https://github.com/user/repo.git", true, None, true);
        assert_eq!(
            order,
            vec![
                CredentialKind::CredentialHelper,
                CredentialKind::InteractivePassword,
            ]
        );
        // HTTPS without helper: interactive only.
        let order = credential_attempt_order("https://host/repo.git", false, None, true);
        assert_eq!(order, vec![CredentialKind::InteractivePassword]);
        // Local path: nothing needed.
        assert!(credential_attempt_order("/srv/repo.git", false, None, false).is_empty());
    }

    #[test]
    fn ssh_url_detection_covers_scp_like() {
        assert!(is_ssh_url("git@github.com:user/repo.git"));
        assert!(is_ssh_url("ssh://git@github.com/user/repo.git"));
        assert!(is_ssh_url("git+ssh://git@host/repo.git"));
        assert!(!is_ssh_url("https://github.com/user/repo.git"));
        assert!(!is_ssh_url("/srv/repos/repo.git"));
        assert!(!is_ssh_url("../repo"));
        assert!(!is_ssh_url("./repo"));
    }

    #[test]
    fn force_push_guard_detects_moved_remote() {
        assert!(verify_force_push_guard(Some("abc"), Some("abc")).is_ok());
        assert!(verify_force_push_guard(None, None).is_ok());
        let moved =
            verify_force_push_guard(Some("abc"), Some("def")).expect_err("moved tip must abort");
        assert!(moved.to_string().contains("moved"));
        assert!(verify_force_push_guard(Some("abc"), None).is_err());
        assert!(verify_force_push_guard(None, Some("def")).is_err());
    }

    #[test]
    fn redaction_masks_url_passwords() {
        assert_eq!(
            redact_url("https://user:s3cret@example.com/repo.git"),
            "https://user:***@example.com/repo.git"
        );
        assert_eq!(
            redact_url("https://tok123@example.com/repo.git"),
            "https://***@example.com/repo.git"
        );
        assert_eq!(
            redact_url("git@github.com:user/repo.git"),
            "git@github.com:user/repo.git"
        );
        assert_eq!(
            redact_url("ssh://git@github.com/user/repo.git"),
            "ssh://git@github.com/user/repo.git"
        );
        assert_eq!(redact_url("/srv/repo.git"), "/srv/repo.git");
        let text = redact_text("failed https://user:pw@host/x (token=abc)", &["abc"]);
        assert!(!text.contains("pw@"), "password must be redacted: {text}");
        assert!(!text.contains("abc"), "secret must be scrubbed: {text}");
        assert!(text.contains("***"));
    }

    #[test]
    fn host_and_user_parse_without_password() {
        assert_eq!(
            parse_remote_host_user("https://user:pw@example.com:8443/repo.git"),
            (Some("example.com".to_string()), Some("user".to_string()))
        );
        assert_eq!(
            parse_remote_host_user("git@github.com:user/repo.git"),
            (Some("github.com".to_string()), Some("git".to_string()))
        );
        assert_eq!(parse_remote_host_user("/srv/repo.git"), (None, None));
    }

    fn config_with(entries: &[(&str, &str)]) -> (tempfile::TempDir, git2::Config) {
        let dir = tempfile::tempdir().expect("tempdir must be creatable");
        let path = dir.path().join("config");
        std::fs::write(&path, "").expect("config file must write");
        let mut config = git2::Config::open(&path).expect("config must open");
        for (key, value) in entries {
            config.set_str(key, value).expect("config key must set");
        }
        (dir, config)
    }

    #[test]
    fn scoped_ssl_verify_key_extracts_url_pattern() {
        assert_eq!(
            scoped_ssl_verify_url("http.https://example.com/.sslverify"),
            Some("https://example.com/")
        );
        assert_eq!(
            scoped_ssl_verify_url("http.https://user:token@example.com:8443/a/b.sslverify"),
            Some("https://user:token@example.com:8443/a/b")
        );
        assert_eq!(scoped_ssl_verify_url("http.sslverify"), None);
        assert_eq!(scoped_ssl_verify_url("https.sslverify"), None);
    }

    #[test]
    fn url_matching_requires_scheme_host_port_user_and_path_boundary() {
        assert_eq!(
            url_match_specificity("https://example.com/", "https://example.com/org/repo.git"),
            Some(1)
        );
        assert_eq!(
            url_match_specificity(
                "https://EXAMPLE.com:443/org/",
                "https://example.com/org/repo.git"
            ),
            Some(5)
        );
        assert_eq!(
            url_match_specificity(
                "https://example.com:8443/",
                "https://example.com/org/repo.git"
            ),
            None
        );
        assert_eq!(
            url_match_specificity("http://example.com/", "https://example.com/org/repo.git"),
            None
        );
        assert_eq!(
            url_match_specificity(
                "https://example.com/org",
                "https://example.com/org2/repo.git"
            ),
            None
        );
        assert_eq!(
            url_match_specificity(
                "https://example.com/org",
                "https://example.com/org/repo.git"
            ),
            Some(4)
        );
        assert_eq!(
            url_match_specificity("https://user@example.com/", "https://example.com/repo.git"),
            None
        );
    }

    #[test]
    fn config_bool_parsing_matches_git_values() {
        assert_eq!(parse_config_bool(None), Some(true));
        assert_eq!(parse_config_bool(Some("false")), Some(false));
        assert_eq!(parse_config_bool(Some("no")), Some(false));
        assert_eq!(parse_config_bool(Some("off")), Some(false));
        assert_eq!(parse_config_bool(Some("0")), Some(false));
        assert_eq!(parse_config_bool(Some("true")), Some(true));
        assert_eq!(parse_config_bool(Some("YES")), Some(true));
        assert_eq!(parse_config_bool(Some("-1")), Some(true));
        assert_eq!(parse_config_bool(Some("maybe")), None);
    }

    #[test]
    fn ssl_verify_reads_plain_and_url_scoped_config() {
        let url = "https://example.com/org/repo.git";
        let (_dir, config) = config_with(&[]);
        assert!(ssl_verify_enabled(&config, url));

        let (_dir, config) = config_with(&[("http.sslVerify", "false")]);
        assert!(!ssl_verify_enabled(&config, url));

        let (_dir, config) = config_with(&[
            ("http.sslVerify", "true"),
            ("http.https://example.com/.sslVerify", "false"),
        ]);
        assert!(!ssl_verify_enabled(&config, url));

        // A URL-scoped true overrides a broad false.
        let (_dir, config) = config_with(&[
            ("http.sslVerify", "false"),
            ("http.https://example.com/org/.sslVerify", "true"),
        ]);
        assert!(ssl_verify_enabled(&config, url));

        // Longest matching path wins.
        let (_dir, config) = config_with(&[
            ("http.https://example.com/.sslVerify", "true"),
            ("http.https://example.com/org/.sslVerify", "false"),
        ]);
        assert!(!ssl_verify_enabled(&config, url));

        // A scoped setting for another host does not affect this remote.
        let (_dir, config) = config_with(&[("http.https://other.example.com/.sslVerify", "false")]);
        assert!(ssl_verify_enabled(&config, url));

        // Invalid booleans keep verification enabled.
        let (_dir, config) = config_with(&[
            ("http.sslVerify", "maybe"),
            ("http.https://example.com/.sslVerify", "also-maybe"),
        ]);
        assert!(ssl_verify_enabled(&config, url));
    }

    #[test]
    fn tls_bypass_only_applies_to_https_rows_with_verification_off() {
        let (_dir, config) = config_with(&[("http.sslVerify", "false")]);
        assert_eq!(
            tls_bypass_host(&config, "https://Example.COM/org/repo.git"),
            Some("example.com".to_string())
        );
        assert_eq!(
            tls_bypass_host(&config, "http://example.com/org/repo.git"),
            None
        );
        assert_eq!(
            tls_bypass_host(&config, "ssh://git@example.com/repo.git"),
            None
        );

        let (_dir, config) = config_with(&[("http.sslVerify", "true")]);
        assert_eq!(
            tls_bypass_host(&config, "https://example.com/org/repo.git"),
            None
        );
    }
}
