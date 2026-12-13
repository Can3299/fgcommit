//! Git hook execution.
//!
//! libgit2 never runs hooks, so FGCommit runs them itself — exactly the
//! hooks git runs for a commit (`pre-commit`, `prepare-commit-msg`,
//! `commit-msg`, `post-commit`), resolved like git: `core.hooksPath`
//! when set, otherwise `<commondir>/hooks`. A hook runs only when the
//! file exists and is executable; a missing or non-executable hook is
//! skipped, mirroring git. Hooks are user code by definition (the same
//! scripts a terminal `git commit` would run); they are executed only
//! on the commit path, never while polling status.

use anyhow::{Context, Result};
use git2::Repository;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Maximum hook output kept for display (bytes of combined output).
const MAX_OUTPUT_BYTES: usize = 8192;

/// Outcome of one hook invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookOutcome {
    /// Whether an executable hook was found and run.
    pub ran: bool,
    /// Whether the hook exited successfully.
    pub success: bool,
    /// Combined stdout/stderr, truncated to a displayable size.
    pub output: String,
}

impl HookOutcome {
    fn skipped() -> Self {
        HookOutcome {
            ran: false,
            success: true,
            output: String::new(),
        }
    }
}

/// Resolve the hooks directory like git: `core.hooksPath` (with `~/`
/// expansion; relative paths resolve against the workdir because hooks
/// run with the workdir as their cwd), else `<commondir>/hooks`.
pub fn hooks_dir(repo: &Repository) -> PathBuf {
    if let Some(configured) = crate::git::config_string(repo, "core.hooksPath") {
        let configured = configured.trim();
        if !configured.is_empty() {
            let path = crate::git::expand_home(Path::new(configured));
            if path.is_absolute() {
                return path;
            }
            let base = repo
                .workdir()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| repo.path().to_path_buf());
            return base.join(path);
        }
    }
    repo.commondir().join("hooks")
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::metadata(path) {
            Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
            Err(_) => false,
        }
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn truncate_output(text: &str) -> String {
    if text.len() <= MAX_OUTPUT_BYTES {
        return text.to_string();
    }
    let mut cut = MAX_OUTPUT_BYTES;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &text[..cut])
}

/// Run the named hook with `args` when an executable hook exists.
///
/// The hook inherits the repository environment git would provide
/// (`GIT_DIR`, `GIT_WORK_TREE`), runs in the workdir, and gets no stdin.
/// Output is captured (bounded for display) rather than streamed to a
/// terminal the GUI does not have.
pub fn run_hook(repo: &Repository, name: &str, args: &[String]) -> Result<HookOutcome> {
    let hook_path = hooks_dir(repo).join(name);
    if !is_executable(&hook_path) {
        return Ok(HookOutcome::skipped());
    }
    let workdir = repo
        .workdir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| repo.path().to_path_buf());
    let output = Command::new(&hook_path)
        .args(args)
        .current_dir(&workdir)
        .env("GIT_DIR", repo.path())
        .env("GIT_WORK_TREE", &workdir)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to run {name} hook {}", hook_path.display()))?;
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok(HookOutcome {
        ran: true,
        success: output.status.success(),
        output: truncate_output(combined.trim()),
    })
}

/// Run a hook and fail when it ran and rejected the operation. The
/// error carries the hook's (bounded) output so the GUI can show why.
pub fn check_hook(repo: &Repository, name: &str, args: &[String]) -> Result<HookOutcome> {
    let outcome = run_hook(repo, name, args)?;
    if outcome.ran && !outcome.success {
        if outcome.output.is_empty() {
            return Err(anyhow::anyhow!("{name} hook failed"));
        }
        return Err(anyhow::anyhow!("{name} hook failed:\n{}", outcome.output));
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::check_hook;
    use anyhow::Result;

    fn repo_with_hook(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let repo_path = dir.path().to_path_buf();
        git2::Repository::init(&repo_path).expect("test repo must init");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let hooks = repo_path.join(".git").join("hooks");
            let hook = hooks.join("pre-commit");
            std::fs::write(&hook, body).expect("hook write must work");
            let mut perms = std::fs::metadata(&hook)
                .expect("hook stat must work")
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&hook, perms).expect("hook chmod must work");
        }
        (dir, repo_path)
    }

    #[test]
    #[cfg(unix)]
    fn failing_hook_rejects() -> Result<()> {
        let (_dir, repo_path) = repo_with_hook("#!/bin/sh\necho blocked-by-hook\nexit 1\n");
        let repo = git2::Repository::open(&repo_path)?;
        let err = check_hook(&repo, "pre-commit", &[]).expect_err("hook must reject");
        assert!(err.to_string().contains("blocked-by-hook"), "{err}");
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn passing_hook_runs_and_missing_hook_skips() -> Result<()> {
        let (_dir, repo_path) = repo_with_hook("#!/bin/sh\nexit 0\n");
        let repo = git2::Repository::open(&repo_path)?;
        let outcome = check_hook(&repo, "pre-commit", &[])?;
        assert!(outcome.ran && outcome.success);
        let missing = check_hook(&repo, "commit-msg", &[])?;
        assert!(!missing.ran);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn non_executable_hook_is_skipped() -> Result<()> {
        // Like git, a hook without the executable bit does not run.
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let repo_path = dir.path().to_path_buf();
        git2::Repository::init(&repo_path).expect("test repo must init");
        let hook = repo_path.join(".git").join("hooks").join("pre-commit");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").expect("hook write must work");
        let repo = git2::Repository::open(&repo_path)?;
        let outcome = check_hook(&repo, "pre-commit", &[])?;
        assert!(!outcome.ran);
        assert!(outcome.success);
        Ok(())
    }
}
