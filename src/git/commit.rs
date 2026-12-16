//! Commit creation via `git2`.
//!
//! One pipeline serves normal commits, amends and merge completions.
//! It honors the repository configuration git would: message cleanup
//! (`commit.cleanup` / `core.commentChar`), sign-off trailers, commit
//! hooks (see [`super::hooks`]) and GPG/SSH/X.509 signing
//! (`commit.gpgsign`, `gpg.format`, `user.signingkey`). Signing fails
//! closed: a configured-but-broken signer aborts the commit instead of
//! silently producing an unsigned one.

use anyhow::{Context, Result};
use git2::Repository;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::git::message::{CleanupMode, append_signoff, cleanup_message};

/// Options for [`create_commit_with_options`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitOptions {
    /// Commit title (first line). For amend, empty title+body keeps the
    /// existing HEAD message.
    pub title: String,
    /// Commit body (everything after the title line).
    pub body: String,
    /// Amend HEAD: reuse its parents and author, take the tree from the
    /// index, and replace the commit in place.
    pub amend: bool,
    /// Append a `Signed-off-by:` trailer for the committer identity.
    pub sign_off: bool,
    /// Sign this commit. `None` follows `commit.gpgsign`.
    pub sign: Option<bool>,
    /// Run commit hooks. Enabled in production; tests for the hook
    /// machinery itself opt in explicitly by leaving this set.
    pub run_hooks: bool,
}

impl CommitOptions {
    /// Options for a normal commit signed per config, with hooks on.
    pub fn new(title: &str, body: &str) -> Self {
        CommitOptions {
            title: title.to_string(),
            body: body.to_string(),
            run_hooks: true,
            ..CommitOptions::default()
        }
    }
}

/// Create a commit from the current index.
///
/// Returns the new commit id as a short string. Fails when the title is
/// empty, when nothing is staged, or when no git identity
/// (`user.name` / `user.email`) is configured.
pub fn create_commit(repo_path: &Path, title: &str, body: &str) -> Result<String> {
    create_commit_with_options(repo_path, &CommitOptions::new(title, body))
}

fn resolve_commit_signature(repo: &Repository) -> Result<git2::Signature<'_>> {
    // No fallback identity: committing under an invented author would
    // silently pollute history. Fail instead, and let the UI surface
    // `GitError::MissingIdentity`, which points the user at the Remote
    // sidebar where the name and email address can be set. Blank values
    // count as missing (this also lets a local blank override a global
    // identity, mirroring how `repo.signature()` resolves config).
    let has_name =
        crate::git::config_string(repo, "user.name").is_some_and(|value| !value.trim().is_empty());
    let has_email =
        crate::git::config_string(repo, "user.email").is_some_and(|value| !value.trim().is_empty());
    if !has_name || !has_email {
        return Err(crate::git::GitError::MissingIdentity.into());
    }
    match repo.signature() {
        Ok(signature)
            if signature.name().is_ok_and(|name| !name.trim().is_empty())
                && signature
                    .email()
                    .is_ok_and(|email| !email.trim().is_empty()) =>
        {
            Ok(signature)
        }
        _ => Err(crate::git::GitError::MissingIdentity.into()),
    }
}

/// Resolve HEAD strictly: a HEAD pointing at a commit that fails to load
/// is an error (silently dropping the parent would create an orphan
/// root and strand history). `Ok(None)` means no commit yet (unborn).
fn resolve_head_commit<'repo>(repo: &'repo Repository) -> Result<Option<git2::Commit<'repo>>> {
    match repo.head() {
        Ok(head) => match head.target() {
            Some(oid) => {
                Ok(Some(repo.find_commit(oid).with_context(|| {
                    format!("failed to resolve HEAD commit {oid}")
                })?))
            }
            None => Ok(None),
        },
        Err(_) => Ok(None),
    }
}

fn resolve_merge_head<'repo>(repo: &'repo Repository) -> Result<Option<git2::Commit<'repo>>> {
    match repo.find_reference("MERGE_HEAD") {
        Ok(reference) => match reference.target() {
            Some(oid) => Ok(Some(repo.find_commit(oid).with_context(|| {
                format!("failed to resolve MERGE_HEAD commit {oid}")
            })?)),
            None => Ok(None),
        },
        Err(_) => Ok(None),
    }
}

fn update_head(
    repo: &Repository,
    oid: git2::Oid,
    branch_name: Option<&str>,
    reflog_message: &str,
) -> Result<()> {
    if repo.head_detached().unwrap_or(false) {
        repo.set_head_detached(oid)
            .with_context(|| format!("failed to move detached HEAD to {oid}"))?;
        return Ok(());
    }
    // Prefer the named branch ref: creating it directly also does the
    // right thing for the first (root) commit on an unborn branch.
    let ref_name = match branch_name {
        Some(name) => format!("refs/heads/{name}"),
        None => "HEAD".to_string(),
    };
    repo.reference(&ref_name, oid, true, reflog_message)
        .with_context(|| format!("failed to update {ref_name} to {oid}"))?;
    Ok(())
}

struct SigningConfig {
    required_by_config: bool,
    format: String,
    program: String,
    key: Option<String>,
}

fn signing_config(repo: &Repository) -> SigningConfig {
    let format = crate::git::config_string(repo, "gpg.format")
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "openpgp".to_string());
    let (program_key, default_program) = match format.as_str() {
        "ssh" => ("gpg.ssh.program", "ssh-keygen"),
        "x509" => ("gpg.x509.program", "gpgsm"),
        _ => ("gpg.openpgp.program", "gpg"),
    };
    let program = crate::git::config_string(repo, program_key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default_program.to_string());
    SigningConfig {
        required_by_config: crate::git::config_bool(repo, "commit.gpgsign").unwrap_or(false),
        format,
        program,
        key: crate::git::config_string(repo, "user.signingkey")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty()),
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_temp_path(repo: &Repository, stem: &str) -> std::path::PathBuf {
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    repo.path()
        .join(format!(".fgcommit-{stem}-{}-{seq}", std::process::id()))
}

fn run_signer(
    program: &str,
    args: &[String],
    stdin_data: Option<&[u8]>,
    workdir: &Path,
) -> Result<String> {
    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .current_dir(workdir)
        .stdin(if stdin_data.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to start signing program `{program}`"))?;
    if let Some(data) = stdin_data {
        let mut stdin = child.stdin.take().context("signer stdin unavailable")?;
        let data = data.to_vec();
        // Buffer-sized writes (commit objects are small); write on a
        // scoped thread anyway so stdout back-pressure cannot deadlock.
        let output = std::thread::scope(|scope| {
            let writer = scope.spawn(move || {
                let written = stdin.write_all(&data);
                drop(stdin);
                written
            });
            let output = child.wait_with_output();
            match writer.join() {
                Ok(Ok(())) => output,
                Ok(Err(err)) => Err(err),
                Err(_) => Err(std::io::Error::other("signer stdin writer thread panicked")),
            }
        });
        let output = output.with_context(|| format!("signing program `{program}` I/O failed"))?;
        return signer_output(program, &output);
    }
    let output = child
        .wait_with_output()
        .with_context(|| format!("signing program `{program}` I/O failed"))?;
    signer_output(program, &output)
}

fn signer_output(program: &str, output: &std::process::Output) -> Result<String> {
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim();
        // gpg writes human details to stderr while `--status-fd=2`
        // interleaves machine lines; both are useful in the error.
        if detail.is_empty() {
            return Err(anyhow::anyhow!(
                "signing program `{program}` failed ({})",
                output.status
            ));
        }
        return Err(anyhow::anyhow!(
            "signing program `{program}` failed ({}): {}",
            output.status,
            detail.chars().take(4096).collect::<String>()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Detached-sign `buffer` with the configured program, returning the
/// armored signature text for `repo.commit_signed`.
fn sign_buffer(
    repo: &Repository,
    repo_path: &Path,
    buffer: &str,
    config: &SigningConfig,
    key: &str,
) -> Result<String> {
    let workdir = repo
        .workdir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| repo_path.to_path_buf());
    match config.format.as_str() {
        "ssh" => {
            // ssh-keygen signs files, not stdin: write the buffer to a
            // temp file in the git dir, sign it, read `<file>.sig`.
            let file = unique_temp_path(repo, "sign");
            let sig_file = {
                let mut name = file.as_os_str().to_owned();
                name.push(".sig");
                std::path::PathBuf::from(name)
            };
            let cleanup = |file: &Path, sig_file: &Path| {
                let _ = std::fs::remove_file(file);
                let _ = std::fs::remove_file(sig_file);
            };
            let result = (|| -> Result<String> {
                std::fs::write(&file, buffer)
                    .with_context(|| format!("cannot write signing buffer {}", file.display()))?;
                let file_arg = file.display().to_string();
                run_signer(
                    &config.program,
                    &[
                        "-Y".to_string(),
                        "sign".to_string(),
                        "-f".to_string(),
                        key.to_string(),
                        "-n".to_string(),
                        "git".to_string(),
                        file_arg,
                    ],
                    None,
                    &workdir,
                )?;
                let signature = std::fs::read_to_string(&sig_file).with_context(|| {
                    format!(
                        "signing program `{}` did not produce {}",
                        config.program,
                        sig_file.display()
                    )
                })?;
                Ok(signature)
            })();
            cleanup(&file, &sig_file);
            result
        }
        "x509" => run_signer(
            &config.program,
            &[
                "--detach-sign".to_string(),
                "--armor".to_string(),
                "-u".to_string(),
                key.to_string(),
            ],
            Some(buffer.as_bytes()),
            &workdir,
        ),
        _ => run_signer(
            &config.program,
            &[
                "--status-fd=2".to_string(),
                "-b".to_string(),
                "-s".to_string(),
                "-a".to_string(),
                "-u".to_string(),
                key.to_string(),
            ],
            Some(buffer.as_bytes()),
            &workdir,
        ),
    }
}

/// Create a commit from the current index with full options.
///
/// Pipeline order mirrors `git commit`: conflict check, `pre-commit`
/// hook, `prepare-commit-msg` hook, cleanup, sign-off trailer,
/// `commit-msg` hook, commit creation (signed when configured),
/// `post-commit` hook, and merge-state cleanup for merge completions.
pub fn create_commit_with_options(repo_path: &Path, options: &CommitOptions) -> Result<String> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;

    let merging = repo.state() == git2::RepositoryState::Merge;
    let merge_head = resolve_merge_head(&repo)?;
    if merging && merge_head.is_none() {
        return Err(anyhow::anyhow!(
            "merge in progress but MERGE_HEAD is missing; abort the merge first"
        ));
    }
    let completing_merge = merging && merge_head.is_some();
    if options.amend && completing_merge {
        return Err(anyhow::anyhow!(
            "cannot amend while a merge is in progress; complete or abort the merge first"
        ));
    }

    let mut index = repo.index().context("failed to read git index")?;
    if index.has_conflicts() {
        return Err(anyhow::anyhow!(
            "unresolved conflicts in the index; resolve them (stage the resolved files) before committing"
        ));
    }
    let tree_id = index.write_tree().context("failed to write index tree")?;
    let tree = repo
        .find_tree(tree_id)
        .context("failed to resolve index tree")?;

    let head_commit = resolve_head_commit(&repo)?;
    let kind_label = if completing_merge {
        "merge"
    } else if options.amend {
        "amend"
    } else {
        "commit"
    };

    // Parents per commit kind. `head_commit`/`merge_head` handles are
    // re-resolved by oid where needed so later code can still borrow
    // the originals (amend author/message).
    let parents: Vec<git2::Commit<'_>> = if completing_merge {
        let head = head_commit
            .as_ref()
            .context("merge in progress but HEAD has no target commit; abort the merge first")?;
        let merged = merge_head
            .as_ref()
            .context("MERGE_HEAD vanished mid-commit")?;
        vec![
            repo.find_commit(head.id())
                .context("failed to resolve HEAD commit")?,
            repo.find_commit(merged.id())
                .context("failed to resolve MERGE_HEAD commit")?,
        ]
    } else if options.amend {
        let head = head_commit
            .as_ref()
            .context("no commit to amend: HEAD has no target commit")?;
        // Resolve by oid: `parents()` items borrow the local `head`
        // reference and cannot escape this block.
        let mut amend_parents = Vec::new();
        for index in 0..head.parent_count() {
            let parent_oid = head
                .parent_id(index)
                .context("failed to resolve HEAD parent")?;
            amend_parents.push(
                repo.find_commit(parent_oid)
                    .context("failed to resolve HEAD parent commit")?,
            );
        }
        amend_parents
    } else {
        match &head_commit {
            Some(head) => vec![
                repo.find_commit(head.id())
                    .context("failed to resolve HEAD commit")?,
            ],
            None => Vec::new(),
        }
    };

    // Refuse empty normal commits (amend/merge may legitimately keep
    // or produce the same tree).
    if !options.amend && !completing_merge {
        if let Some(head) = &head_commit
            && head.tree_id() == tree_id
        {
            return Err(crate::git::GitError::NothingStaged.into());
        }
        if head_commit.is_none() && index.is_empty() {
            return Err(crate::git::GitError::NothingStaged.into());
        }
    }

    let committer = resolve_commit_signature(&repo)?;
    let author = if options.amend {
        // Amend preserves the original author (identity and timestamp).
        head_commit.as_ref().context("no commit to amend")?.author()
    } else {
        resolve_commit_signature(&repo)?
    };

    // Compose the message.
    let cleanup_cfg = crate::git::config_string(&repo, "commit.cleanup");
    let mode = CleanupMode::from_config(cleanup_cfg.as_deref());
    let comment_char = crate::git::comment_char(&repo);
    let mut message = compose_message(options, head_commit.as_ref());
    message = cleanup_message(&message, mode, comment_char);

    // Message file shared with the hooks, mirroring `.git/COMMIT_EDITMSG`.
    let message_path = repo.path().join("COMMIT_EDITMSG");
    if options.run_hooks {
        crate::git::hooks::check_hook(&repo, "pre-commit", &[])?;
    }
    std::fs::write(&message_path, &message)
        .with_context(|| format!("cannot write {}", message_path.display()))?;
    if options.run_hooks {
        let (source, sha) = if completing_merge {
            (
                "merge",
                merge_head
                    .as_ref()
                    .map(|c| c.id().to_string())
                    .unwrap_or_default(),
            )
        } else if options.amend {
            (
                "commit",
                head_commit
                    .as_ref()
                    .map(|c| c.id().to_string())
                    .unwrap_or_default(),
            )
        } else {
            ("", String::new())
        };
        crate::git::hooks::check_hook(
            &repo,
            "prepare-commit-msg",
            &[message_path.display().to_string(), source.to_string(), sha],
        )?;
        let edited = std::fs::read_to_string(&message_path)
            .with_context(|| format!("cannot read {}", message_path.display()))?;
        message = cleanup_message(&edited, mode, comment_char);
    }

    if options.sign_off {
        let name = committer.name().unwrap_or("").to_string();
        let email = committer.email().unwrap_or("").to_string();
        if !name.is_empty() || !email.is_empty() {
            message = append_signoff(&message, &name, &email);
        }
    }

    if options.run_hooks {
        std::fs::write(&message_path, &message)
            .with_context(|| format!("cannot write {}", message_path.display()))?;
        crate::git::hooks::check_hook(&repo, "commit-msg", &[message_path.display().to_string()])?;
        let edited = std::fs::read_to_string(&message_path)
            .with_context(|| format!("cannot read {}", message_path.display()))?;
        message = cleanup_message(&edited, mode, comment_char);
    }

    let title_line = message.lines().next().unwrap_or("").trim();
    if title_line.is_empty() {
        return Err(crate::git::GitError::EmptyTitle.into());
    }

    let parent_refs: Vec<&git2::Commit<'_>> = parents.iter().collect();
    let signing = signing_config(&repo);
    let should_sign = options.sign.unwrap_or(signing.required_by_config);
    let reflog = format!("commit ({kind_label}): {title_line}");
    let oid = if should_sign {
        let key = signing.key.clone().context(
            "commit signing is enabled but user.signingkey is not configured; \
             configure a signing key or turn signing off for this commit",
        )?;
        if !matches!(signing.format.as_str(), "openpgp" | "ssh" | "x509") {
            return Err(anyhow::anyhow!(
                "unsupported gpg.format `{}` (expected openpgp, ssh or x509)",
                signing.format
            ));
        }
        let buffer = repo
            .commit_create_buffer(&author, &committer, &message, &tree, &parent_refs)
            .context("failed to create commit buffer")?;
        let buffer =
            String::from_utf8(buffer.to_vec()).context("commit buffer is not valid UTF-8")?;
        let signature =
            sign_buffer(&repo, repo_path, &buffer, &signing, &key).with_context(|| {
                format!(
                    "failed to sign commit with {} (format {})",
                    signing.program, signing.format
                )
            })?;
        let oid = repo
            .commit_signed(&buffer, signature.trim(), Some("gpgsig"))
            .context("failed to store signed commit")?;
        let branch_name = repo
            .head()
            .ok()
            .and_then(|head| head.shorthand().ok().map(str::to_string))
            .filter(|_| !repo.head_detached().unwrap_or(false));
        update_head(&repo, oid, branch_name.as_deref(), &reflog)?;
        oid
    } else if options.amend {
        // libgit2 refuses a HEAD ref update when the first parent is
        // not the current tip (always true for amend), so create the
        // object unattached and move HEAD ourselves.
        let oid = repo
            .commit(None, &author, &committer, &message, &tree, &parent_refs)
            .context("failed to create amend commit")?;
        let branch_name = repo
            .head()
            .ok()
            .and_then(|head| head.shorthand().ok().map(str::to_string))
            .filter(|_| !repo.head_detached().unwrap_or(false));
        update_head(&repo, oid, branch_name.as_deref(), &reflog)?;
        oid
    } else {
        repo.commit(
            Some("HEAD"),
            &author,
            &committer,
            &message,
            &tree,
            &parent_refs,
        )
        .context("failed to create commit")?
    };

    if options.run_hooks {
        match crate::git::hooks::run_hook(&repo, "post-commit", &[]) {
            Ok(outcome) if outcome.ran && !outcome.success => {
                log::warn!("post-commit hook failed: {}", outcome.output);
            }
            Ok(_) => {}
            Err(err) => log::warn!("post-commit hook could not run: {err:#}"),
        }
    }
    if completing_merge {
        repo.cleanup_state()
            .context("failed to clear merge state after completing the merge")?;
    }

    Ok(oid.to_string())
}

fn compose_message(options: &CommitOptions, head_commit: Option<&git2::Commit<'_>>) -> String {
    let title = options.title.trim();
    let body = options.body.trim();
    if title.is_empty()
        && body.is_empty()
        && options.amend
        && let Some(head) = head_commit
        && let Ok(existing) = head.message()
    {
        return existing.to_string();
    }
    if body.is_empty() {
        title.to_string()
    } else if title.is_empty() {
        body.to_string()
    } else {
        format!("{title}\n\n{body}")
    }
}

#[cfg(test)]
mod tests {
    use super::signing_config;
    use anyhow::Result;
    use std::path::Path;

    fn init_repo(dir: &Path) -> git2::Repository {
        let repo = git2::Repository::init(dir).expect("test repo must init");
        let mut cfg = repo.config().expect("config must load");
        cfg.set_str("user.name", "Test User")
            .expect("config write must work");
        cfg.set_str("user.email", "test@example.com")
            .expect("config write must work");
        repo
    }

    fn write_and_stage(dir: &Path, name: &str, content: &str) {
        std::fs::write(dir.join(name), content).expect("write must work");
        crate::git::stage::stage_file(dir, Path::new(name)).expect("stage must work");
    }

    #[test]
    fn signing_config_defaults_to_openpgp_gpg() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = init_repo(dir.path());
        let config = signing_config(&repo);
        assert_eq!(config.format, "openpgp");
        assert_eq!(config.program, "gpg");
        assert!(!config.required_by_config);
        Ok(())
    }

    #[test]
    fn amend_preserves_author_and_rewords() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _ = init_repo(dir.path());
        write_and_stage(dir.path(), "a.txt", "one\n");
        let first = crate::git::create_commit(dir.path(), "original title", "original body")?;

        // Backdate-change nothing: amend with a new message only.
        let mut opts = crate::git::CommitOptions::new("new title", "");
        opts.amend = true;
        let amended = crate::git::create_commit_with_options(dir.path(), &opts)?;

        let repo = git2::Repository::open(dir.path())?;
        let first_commit = repo.find_commit(first.parse()?)?;
        let amended_commit = repo.find_commit(amended.parse()?)?;
        assert_eq!(
            amended_commit.parent_count(),
            0,
            "root amend keeps no parents"
        );
        assert_eq!(
            amended_commit.author().name().unwrap_or(""),
            first_commit.author().name().unwrap_or(""),
            "author identity preserved"
        );
        assert_eq!(
            amended_commit.author().when(),
            first_commit.author().when(),
            "author timestamp preserved"
        );
        assert_eq!(
            amended_commit.summary().expect("summary must load"),
            Some("new title")
        );
        assert_eq!(amended_commit.tree_id(), first_commit.tree_id());
        // History still has exactly one commit (replaced, not appended).
        let history = crate::git::load_history(dir.path(), 10)?;
        assert_eq!(history.len(), 1);
        Ok(())
    }

    #[test]
    fn amend_without_message_keeps_existing_message() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _ = init_repo(dir.path());
        write_and_stage(dir.path(), "a.txt", "one\n");
        crate::git::create_commit(dir.path(), "keep me", "body text")?;
        write_and_stage(dir.path(), "a.txt", "two\n");
        let opts = crate::git::CommitOptions {
            amend: true,
            run_hooks: true,
            ..crate::git::CommitOptions::default()
        };
        let amended = crate::git::create_commit_with_options(dir.path(), &opts)?;
        let repo = git2::Repository::open(dir.path())?;
        let commit = repo.find_commit(amended.parse()?)?;
        assert_eq!(
            commit.summary().expect("summary must load"),
            Some("keep me")
        );
        Ok(())
    }

    #[test]
    fn signoff_trailer_is_stored() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _ = init_repo(dir.path());
        write_and_stage(dir.path(), "a.txt", "one\n");
        let mut opts = crate::git::CommitOptions::new("title", "");
        opts.sign_off = true;
        let oid = crate::git::create_commit_with_options(dir.path(), &opts)?;
        let repo = git2::Repository::open(dir.path())?;
        let commit = repo.find_commit(oid.parse()?)?;
        let message = commit.message().unwrap_or("");
        assert!(
            message.contains("Signed-off-by: Test User <test@example.com>"),
            "message was: {message}"
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn signed_commit_carries_gpgsig_header() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let repo = init_repo(dir.path());
        // Fake signer: deterministic signature regardless of input.
        let signer = dir.path().join("fake-gpg");
        std::fs::write(
            &signer,
            "#!/bin/sh\ncat >/dev/null\nprintf -- '-----BEGIN PGP SIGNATURE-----\\n\\nZmFrZQ==\\n-----END PGP SIGNATURE-----\\n'\n",
        )?;
        let mut perms = std::fs::metadata(&signer)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&signer, perms)?;
        let mut cfg = repo.config()?;
        cfg.set_str("user.signingkey", "DEADBEEF")?;
        cfg.set_str("gpg.openpgp.program", &signer.display().to_string())?;

        write_and_stage(dir.path(), "a.txt", "one\n");
        let mut opts = crate::git::CommitOptions::new("signed title", "");
        opts.sign = Some(true);
        let oid = crate::git::create_commit_with_options(dir.path(), &opts)?;

        let repo = git2::Repository::open(dir.path())?;
        assert_eq!(
            repo.head()?.target().map(|o| o.to_string()),
            Some(oid.clone()),
            "HEAD must move to the signed commit"
        );
        let commit = repo.find_commit(oid.parse()?)?;
        assert_eq!(commit.parent_count(), 0);
        let (signature, _content) = repo.extract_signature(&commit.id(), Some("gpgsig"))?;
        assert!(
            String::from_utf8_lossy(&signature).contains("BEGIN PGP SIGNATURE"),
            "commit must carry a PGP gpgsig header"
        );
        Ok(())
    }

    #[test]
    fn commit_without_identity_fails_and_creates_no_commit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = git2::Repository::init(dir.path())?;
        // Blank the local identity explicitly so a global/system identity
        // on the host running the tests cannot leak in and mask the
        // missing-identity path.
        let mut cfg = repo.config()?;
        cfg.set_str("user.name", "")?;
        cfg.set_str("user.email", "")?;
        drop(cfg);
        drop(repo);

        write_and_stage(dir.path(), "a.txt", "one\n");
        let err = crate::git::create_commit(dir.path(), "title", "")
            .expect_err("commit without a git identity must fail");
        let message = format!("{err:#}");
        assert!(
            message.contains("name and email") && message.contains("Remote sidebar"),
            "error must point at the Remote sidebar: {message}"
        );

        // No commit may be created under a fallback identity.
        let repo = git2::Repository::open(dir.path())?;
        assert!(
            repo.head().ok().and_then(|head| head.target()).is_none(),
            "HEAD must stay unborn after a refused commit"
        );
        Ok(())
    }

    #[test]
    fn signing_without_key_fails_closed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _ = init_repo(dir.path());
        write_and_stage(dir.path(), "a.txt", "one\n");
        let mut opts = crate::git::CommitOptions::new("title", "");
        opts.sign = Some(true);
        let err = crate::git::create_commit_with_options(dir.path(), &opts)
            .expect_err("missing signing key must fail");
        assert!(err.to_string().contains("user.signingkey"), "{err}");
        Ok(())
    }
}
