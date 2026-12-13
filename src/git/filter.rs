//! Custom clean/smudge filter drivers (including Git LFS).
//!
//! libgit2 applies only its built-in filters (CRLF, ident); it never
//! runs `filter.<driver>.clean/smudge/process` commands. Without this
//! layer, staging an LFS file would commit the raw bytes instead of the
//! pointer file — silent repository corruption. FGCommit therefore:
//!
//! * resolves the `filter` attribute per path via libgit2,
//! * runs the configured one-shot `clean` command (or `git-lfs clean`
//!   for the `lfs` driver) when staging, writing the cleaned blob
//!   directly into the index, and
//! * runs the matching `smudge` command after checkouts/resets that
//!   materialize filtered blobs into the workdir.
//!
//! Long-running `process` filter drivers are refused with an explicit
//! error (except `lfs`, which is handled through the `git-lfs` binary's
//! own clean/smudge subcommands) rather than silently bypassed.

use anyhow::{Context, Result};
use git2::{AttrValue, Repository};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Refuse to run clean filters over inputs larger than this; the
/// cleaned result is buffered to write its blob.
pub const MAX_FILTER_BYTES: u64 = 256 * 1024 * 1024;

/// One configured filter driver (`filter.<name>.*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterDriver {
    pub name: String,
    pub clean: Option<String>,
    pub smudge: Option<String>,
    pub process: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Clean,
    Smudge,
}

enum FilterCommand {
    /// Configured shell snippet (`sh -c`), `%f` already substituted.
    Shell(String),
    /// `git-lfs clean|smudge -- <path>` invoked directly.
    GitLfs(Direction),
}

impl FilterCommand {
    fn build(&self, repo_path: &Path, rel_path: &Path, workdir: &Path) -> Command {
        let mut cmd = match self {
            FilterCommand::Shell(snippet) => {
                let mut command = Command::new("sh");
                command.arg("-c").arg(snippet);
                command
            }
            FilterCommand::GitLfs(direction) => {
                let mut command = Command::new("git-lfs");
                command
                    .arg(match direction {
                        Direction::Clean => "clean",
                        Direction::Smudge => "smudge",
                    })
                    .arg("--")
                    .arg(rel_path.as_os_str());
                command
            }
        };
        let git_dir = Repository::open(repo_path)
            .map(|repo| repo.path().to_path_buf())
            .unwrap_or_else(|_| repo_path.join(".git"));
        cmd.current_dir(workdir).env("GIT_DIR", git_dir);
        cmd
    }

    fn describe(&self) -> String {
        match self {
            FilterCommand::Shell(snippet) => snippet.clone(),
            FilterCommand::GitLfs(Direction::Clean) => "git-lfs clean".to_string(),
            FilterCommand::GitLfs(Direction::Smudge) => "git-lfs smudge".to_string(),
        }
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The `filter` attribute value for a path (`None` when unspecified or
/// boolean-set rather than named).
pub fn filter_name_for_path(repo: &Repository, rel_path: &Path) -> Option<String> {
    let raw = repo
        .get_attr(rel_path, "filter", git2::AttrCheckFlags::default())
        .ok()?;
    match AttrValue::from_string(raw) {
        // libgit2 also surfaces boolean states as sentinel strings;
        // a bare `filter` flag (no driver name) is not a driver.
        AttrValue::String("%(true)" | "%(false)" | "%(unspecified)") => None,
        AttrValue::String(name) if !name.trim().is_empty() => Some(name.trim().to_string()),
        _ => None,
    }
}

/// Resolve the full driver configured for a path, if it has a `filter`
/// attribute naming one.
#[allow(dead_code)] // exercised by tests; production paths use the open-repo form
pub fn filter_driver_for_path(repo_path: &Path, rel_path: &Path) -> Result<Option<FilterDriver>> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    Ok(driver_for_open_repo(&repo, rel_path))
}

fn driver_for_open_repo(repo: &Repository, rel_path: &Path) -> Option<FilterDriver> {
    let name = filter_name_for_path(repo, rel_path)?;
    Some(FilterDriver {
        clean: crate::git::config_string(repo, &format!("filter.{name}.clean")),
        smudge: crate::git::config_string(repo, &format!("filter.{name}.smudge")),
        process: crate::git::config_string(repo, &format!("filter.{name}.process")),
        name,
    })
}

/// Whether a path is governed by a custom filter driver. Such paths
/// must go through clean/smudge handling; plain `index.add_path` /
/// checkout would bypass the driver.
pub fn has_filter_driver(repo: &Repository, rel_path: &Path) -> bool {
    driver_for_open_repo(repo, rel_path).is_some()
}

fn resolve_command(
    driver: &FilterDriver,
    direction: Direction,
    rel_path: &Path,
) -> Result<FilterCommand> {
    let configured = match direction {
        Direction::Clean => &driver.clean,
        Direction::Smudge => &driver.smudge,
    };
    if let Some(snippet) = configured {
        let snippet = snippet.trim();
        if !snippet.is_empty() {
            let substituted = snippet.replace("%f", &shell_quote(&rel_path.display().to_string()));
            return Ok(FilterCommand::Shell(substituted));
        }
    }
    if driver.name == "lfs" {
        return Ok(FilterCommand::GitLfs(direction));
    }
    if driver.process.is_some() {
        return Err(anyhow::anyhow!(
            "filter driver '{}' only provides a long-running process command, \
             which FGCommit does not run; configure a one-shot clean/smudge \
             command or stage this file with the git CLI",
            driver.name
        ));
    }
    let what = match direction {
        Direction::Clean => "clean",
        Direction::Smudge => "smudge",
    };
    Err(anyhow::anyhow!(
        "filter driver '{}' has no {what} command configured; refusing to \
         bypass it and corrupt the result",
        driver.name
    ))
}

fn workdir_of(repo: &Repository, repo_path: &Path) -> PathBuf {
    repo.workdir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| repo_path.to_path_buf())
}

fn check_output(
    status: std::process::ExitStatus,
    command: &FilterCommand,
    stderr: &[u8],
) -> Result<()> {
    if status.success() {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(stderr);
    let detail = detail.trim();
    if detail.is_empty() {
        Err(anyhow::anyhow!(
            "filter command `{}` failed",
            command.describe()
        ))
    } else {
        Err(anyhow::anyhow!(
            "filter command `{}` failed: {}\n{}",
            command.describe(),
            status,
            detail.chars().take(4096).collect::<String>()
        ))
    }
}

/// Run a filter command over `input` bytes, returning stdout bytes.
fn run_filter_bytes(
    command: FilterCommand,
    repo_path: &Path,
    rel_path: &Path,
    workdir: &Path,
    input: &[u8],
) -> Result<Vec<u8>> {
    let mut cmd = command.build(repo_path, rel_path, workdir);
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to start filter command `{}`", command.describe()))?;
    let mut stdin = child.stdin.take().context("filter stdin unavailable")?;
    let input = input.to_vec();
    // Write stdin from a scoped thread so a large stdout cannot deadlock
    // against a blocked stdin write.
    let write_result = std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let written = stdin.write_all(&input);
            drop(stdin);
            written
        });
        let output = child.wait_with_output();
        match writer.join() {
            Ok(Ok(())) => output,
            Ok(Err(err)) => Err(err),
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "filter stdin writer thread panicked",
            )),
        }
    });
    let output = write_result.context("filter command I/O failed")?;
    check_output(output.status, &command, &output.stderr)?;
    Ok(output.stdout)
}

/// Run clean over `input`, returning the bytes to store in the index.
#[allow(dead_code)] // exercised by tests; production staging cleans via files
pub fn clean_bytes(repo_path: &Path, rel_path: &Path, input: &[u8]) -> Result<Vec<u8>> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let Some(driver) = driver_for_open_repo(&repo, rel_path) else {
        return Ok(input.to_vec());
    };
    let command = resolve_command(&driver, Direction::Clean, rel_path)?;
    let workdir = workdir_of(&repo, repo_path);
    run_filter_bytes(command, repo_path, rel_path, &workdir, input)
}

/// Clean a workdir file and stage the resulting blob for `rel_path`.
/// Returns `true` when a filter driver handled the staging, `false`
/// when the caller should use the plain path-based staging.
pub fn stage_filtered_file(repo_path: &Path, rel_path: &Path) -> Result<bool> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let Some(driver) = driver_for_open_repo(&repo, rel_path) else {
        return Ok(false);
    };
    let command = resolve_command(&driver, Direction::Clean, rel_path)?;
    let absolute = crate::git::resolve_inside_repo(repo_path, rel_path)?;
    let meta = std::fs::metadata(&absolute)
        .with_context(|| format!("cannot read {}", rel_path.display()))?;
    if meta.len() > MAX_FILTER_BYTES {
        return Err(anyhow::anyhow!(
            "file {} is {} bytes, over the {} byte limit for filtered staging",
            rel_path.display(),
            meta.len(),
            MAX_FILTER_BYTES
        ));
    }
    let raw =
        std::fs::read(&absolute).with_context(|| format!("cannot read {}", rel_path.display()))?;
    let workdir = workdir_of(&repo, repo_path);
    let cleaned = run_filter_bytes(command, repo_path, rel_path, &workdir, &raw)?;

    let mut index = repo.index().context("failed to read git index")?;
    let entry = filtered_index_entry(repo_path, rel_path, &absolute, &index);
    index
        .add_frombuffer(&entry, &cleaned)
        .with_context(|| format!("failed to stage filtered {}", rel_path.display()))?;
    index.write().context("failed to write git index")?;
    Ok(true)
}

/// Index entry for a filtered file: stat data from the existing entry
/// when present (precise `racily clean` behavior), else from metadata.
fn filtered_index_entry(
    _repo_path: &Path,
    rel_path: &Path,
    absolute: &Path,
    index: &git2::Index,
) -> git2::IndexEntry {
    if let Some(existing) = index.get_path(rel_path, 0) {
        return existing;
    }
    let meta = std::fs::metadata(absolute).ok();
    let (mode, size, ctime, mtime, dev, ino, uid, gid) = match &meta {
        Some(meta) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let exec = meta.mode() & 0o111 != 0;
                (
                    if exec { 0o100755 } else { 0o100644 },
                    meta.len() as u32,
                    git2::IndexTime::new(meta.ctime() as i32, meta.ctime_nsec() as u32),
                    git2::IndexTime::new(meta.mtime() as i32, meta.mtime_nsec() as u32),
                    meta.dev() as u32,
                    meta.ino() as u32,
                    meta.uid(),
                    meta.gid(),
                )
            }
            #[cfg(not(unix))]
            {
                (
                    0o100644,
                    meta.len() as u32,
                    git2::IndexTime::new(0, 0),
                    git2::IndexTime::new(0, 0),
                    0,
                    0,
                    0,
                    0,
                )
            }
        }
        None => (
            0o100644,
            0,
            git2::IndexTime::new(0, 0),
            git2::IndexTime::new(0, 0),
            0,
            0,
            0,
            0,
        ),
    };
    let mut path_bytes = rel_path.as_os_str().as_encoded_bytes().to_vec();
    while path_bytes.last() == Some(&b'/') {
        path_bytes.pop();
    }
    git2::IndexEntry {
        ctime,
        mtime,
        dev,
        ino,
        mode,
        uid,
        gid,
        file_size: size,
        id: git2::Oid::ZERO_SHA1,
        flags: 0,
        flags_extended: 0,
        path: path_bytes,
    }
}

/// Run smudge over the workdir file at `rel_path`, in place. Files
/// without a filter driver (or missing files) are left untouched.
pub fn smudge_worktree_file(repo_path: &Path, rel_path: &Path) -> Result<()> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let Some(driver) = driver_for_open_repo(&repo, rel_path) else {
        return Ok(());
    };
    let command = resolve_command(&driver, Direction::Smudge, rel_path)?;
    let joined = repo_path.join(rel_path);
    if !joined.is_file() {
        return Ok(());
    }
    let absolute = crate::git::resolve_inside_repo(repo_path, rel_path)?;
    let workdir = workdir_of(&repo, repo_path);
    let permissions = std::fs::metadata(&absolute).map(|m| m.permissions());
    // Stream through a sibling temp file so large smudged outputs
    // (typical LFS payloads) never buffer in memory.
    let tmp_name = format!(".fgcommit-smudge-{}", std::process::id());
    let tmp_path = absolute.with_file_name(tmp_name);
    let result = (|| -> Result<()> {
        let input = std::fs::File::open(&absolute)
            .with_context(|| format!("cannot read {}", rel_path.display()))?;
        let output_file = std::fs::File::create(&tmp_path)
            .with_context(|| format!("cannot write smudge output for {}", rel_path.display()))?;
        let mut cmd = command.build(repo_path, rel_path, &workdir);
        let mut child = cmd
            .stdin(Stdio::from(input))
            .stdout(Stdio::from(output_file))
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to start filter command `{}`", command.describe()))?;
        let mut stderr_pipe = child.stderr.take().context("filter stderr unavailable")?;
        let stderr_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr_pipe.by_ref().take(8192).read_to_end(&mut buf);
            buf
        });
        let status = child.wait().context("filter command failed to finish")?;
        let stderr = stderr_thread.join().unwrap_or_default();
        check_output(status, &command, &stderr)?;
        if let Ok(perms) = permissions {
            let _ = std::fs::set_permissions(&tmp_path, perms);
        }
        std::fs::rename(&tmp_path, &absolute)
            .with_context(|| format!("cannot replace {}", rel_path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

/// Smudge every index entry that has a filter driver. Used after bulk
/// checkout/reset operations that materialize pointer blobs.
pub fn smudge_all_index_files(repo_path: &Path) -> Result<()> {
    let repo = Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let index = repo.index().context("failed to read git index")?;
    let paths: Vec<PathBuf> = index
        .iter()
        .map(|entry| crate::git::path_from_bytes(&entry.path))
        .collect();
    drop(index);
    for path in &paths {
        smudge_worktree_file(repo_path, path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{clean_bytes, filter_driver_for_path};

    fn fixture(
        attributes: &str,
        config: &[(&str, &str)],
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let repo_path = dir.path().to_path_buf();
        let repo = git2::Repository::init(&repo_path).expect("test repo must init");
        let mut cfg = repo.config().expect("config must load");
        for (key, value) in config {
            cfg.set_str(key, value).expect("config write must work");
        }
        std::fs::write(repo_path.join(".gitattributes"), attributes)
            .expect("attributes write must work");
        (dir, repo_path)
    }

    #[test]
    fn driver_resolution_reads_config() {
        let (_dir, repo_path) = fixture(
            "*.up filter=upper\n",
            &[
                ("filter.upper.clean", "tr a-z A-Z"),
                ("filter.upper.smudge", "tr A-Z a-z"),
            ],
        );
        let driver = filter_driver_for_path(&repo_path, std::path::Path::new("a.up"))
            .expect("driver lookup must work")
            .expect("driver must resolve");
        assert_eq!(driver.name, "upper");
        assert_eq!(driver.clean.as_deref(), Some("tr a-z A-Z"));
    }

    #[test]
    fn clean_runs_configured_command() {
        let (_dir, repo_path) = fixture(
            "*.up filter=upper\n",
            &[("filter.upper.clean", "tr a-z A-Z")],
        );
        let cleaned = clean_bytes(&repo_path, std::path::Path::new("a.up"), b"abc\n")
            .expect("clean must run");
        assert_eq!(cleaned, b"ABC\n");
    }

    #[test]
    fn no_attribute_is_identity() {
        let (_dir, repo_path) = fixture("", &[]);
        let cleaned = clean_bytes(&repo_path, std::path::Path::new("plain.txt"), b"abc\n")
            .expect("identity clean must work");
        assert_eq!(cleaned, b"abc\n");
    }

    #[test]
    fn process_only_driver_is_refused() {
        let (_dir, repo_path) = fixture(
            "*.up filter=upper\n",
            &[("filter.upper.process", "some-long-running-filter")],
        );
        let err = clean_bytes(&repo_path, std::path::Path::new("a.up"), b"abc\n")
            .expect_err("process-only driver must be refused");
        assert!(err.to_string().contains("process"), "{err}");
    }
}
