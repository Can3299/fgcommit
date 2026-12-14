//! Persistence for the multi-repository list.
//!
//! The store lives at `$XDG_CONFIG_HOME/fgcommit/repositories.json`
//! (falling back to `$HOME/.config/fgcommit/repositories.json`) and is
//! written atomically: serialize to a temporary file in the same
//! directory, fsync, then rename over the destination, so a crash or a
//! second instance can never leave a torn file behind. A file that
//! fails to parse (or has an unsupported version) is quarantined to
//! `repositories.json.bak` by the caller instead of being silently
//! overwritten.

use crate::app::state::RightPanel;
use crate::git::remote::RemoteCredentialPreference;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// On-disk format version written by this build.
pub const STORE_VERSION: u32 = 2;

/// Version 1 store shape, kept only so `load_from` can migrate it:
/// `sidebar_open=true` meant the repositories sidebar was open.
#[derive(Debug, Clone, Deserialize)]
struct RepositoryStoreV1 {
    #[serde(default)]
    sidebar_open: bool,
    #[serde(default)]
    active: Option<String>,
    #[serde(default)]
    repositories: Vec<String>,
}

/// File name of the persisted repository list inside the config dir.
const STORE_FILE_NAME: &str = "repositories.json";
/// Quarantine name for an unreadable store file.
const BACKUP_FILE_NAME: &str = "repositories.json.bak";

/// Serialized form of the repository list. Repository paths are stored
/// as strings; a repository whose path is not valid UTF-8 cannot be
/// represented here and is skipped on save (it still works for the
/// current session).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryStore {
    /// Format version; anything newer than [`STORE_VERSION`] is rejected
    /// (version 1 files are migrated, see `load_from`).
    pub version: u32,
    /// Which right-hand panel was open at last save, as a
    /// [`RightPanel`] string (`"none"` / `"repositories"` / `"origin"`).
    #[serde(default)]
    pub right_panel: String,
    /// Canonical path of the last active repository, if any.
    pub active: Option<String>,
    /// Canonical repository workdirs, in display order.
    pub repositories: Vec<String>,
    /// Per-repository/per-remote credential preferences. Non-secrets
    /// only (username, auth kind, SSH key path); passwords and tokens
    /// are session-only and never written here.
    #[serde(default)]
    pub remote_credentials: Vec<RemoteCredentialPreference>,
}

impl Default for RepositoryStore {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            right_panel: RightPanel::None.as_str().to_string(),
            active: None,
            repositories: Vec::new(),
            remote_credentials: Vec::new(),
        }
    }
}

impl RepositoryStore {
    /// The persisted right-hand panel (unknown strings read as none).
    pub fn right_panel_open(&self) -> RightPanel {
        RightPanel::from_stored_str(&self.right_panel)
    }

}

impl RepositoryStore {
    /// Load the store at `path`. `Ok(None)` means the file does not
    /// exist yet (first run); `Err` means it exists but is unreadable,
    /// malformed, or from an unsupported version and should be
    /// quarantined by the caller.
    pub fn load_from(path: &Path) -> Result<Option<Self>> {
        let contents = match std::fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        // Peek at the version first: v1 files migrate (`sidebar_open`
        // becomes the Repositories panel), v2 loads directly, anything
        // newer (or unversioned) is rejected so the caller quarantines
        // it instead of silently discarding a newer build's data.
        let peek: serde_json::Value = serde_json::from_str(&contents)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        let version = peek.get("version").and_then(|v| v.as_u64());
        let mut store = match version {
            Some(v) if v == u64::from(STORE_VERSION) => serde_json::from_value::<Self>(peek)
                .with_context(|| format!("failed to parse {}", path.display()))?,
            Some(1) => {
                let v1: RepositoryStoreV1 = serde_json::from_value(peek)
                    .with_context(|| format!("failed to parse {}", path.display()))?;
                Self {
                    version: STORE_VERSION,
                    right_panel: if v1.sidebar_open {
                        RightPanel::Repositories.as_str().to_string()
                    } else {
                        RightPanel::None.as_str().to_string()
                    },
                    active: v1.active,
                    repositories: v1.repositories,
                    remote_credentials: Vec::new(),
                }
            }
            other => {
                anyhow::bail!(
                    "unsupported repositories format version {} in {} (expected {STORE_VERSION})",
                    other.map_or("unknown".to_string(), |v| v.to_string()),
                    path.display()
                );
            }
        };
        store.version = STORE_VERSION;
        // Dedupe while preserving order, and drop empty entries left by
        // a hand-edited file.
        let mut seen = std::collections::HashSet::new();
        let mut deduped = Self {
            active: store.active.take().filter(|active| !active.is_empty()),
            ..store
        };
        deduped.retain(|repo| !repo.is_empty() && seen.insert(repo.clone()));
        Ok(Some(deduped))
    }

    /// Atomically replace the store file at `path` with `store`.
    pub fn save_to(path: &Path, store: &Self) -> Result<()> {
        let parent = path
            .parent()
            .with_context(|| format!("repositories file {} has no parent", path.display()))?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // The fgcommit config dir holds local paths; keep it private.
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        let tmp_name = format!("repositories.json.tmp.{}", std::process::id());
        let tmp_path = parent.join(tmp_name);
        let result = (|| -> Result<()> {
            let serialized = serde_json::to_string_pretty(store)
                .context("failed to serialize repositories list")?;
            std::fs::write(&tmp_path, serialized)
                .with_context(|| format!("failed to write {}", tmp_path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
            }
            let file = std::fs::File::open(&tmp_path)
                .with_context(|| format!("failed to open {}", tmp_path.display()))?;
            file.sync_all()
                .with_context(|| format!("failed to flush {}", tmp_path.display()))?;
            std::fs::rename(&tmp_path, path).with_context(|| {
                format!(
                    "failed to replace {} with {}",
                    path.display(),
                    tmp_path.display()
                )
            })?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        result
    }

    /// Drop empty entries and duplicates (keeping first occurrences).
    fn retain<F>(&mut self, keep: F)
    where
        F: FnMut(&String) -> bool,
    {
        let mut keep = keep;
        self.repositories.retain(|repo| keep(repo));
    }
}

/// Move an unreadable store file aside so the next save starts clean
/// without destroying the evidence. Best effort: failures are logged by
/// the caller-visible `Err`, never panicked on.
pub fn quarantine(path: &Path) -> Result<PathBuf> {
    let backup = path.with_file_name(BACKUP_FILE_NAME);
    if backup.exists() {
        std::fs::remove_file(&backup)
            .with_context(|| format!("failed to replace {}", backup.display()))?;
    }
    std::fs::rename(path, &backup).with_context(|| {
        format!(
            "failed to move {} aside to {}",
            path.display(),
            backup.display()
        )
    })?;
    Ok(backup)
}

/// Resolve the store file from `XDG_CONFIG_HOME` / `HOME` values.
/// A relative or empty `XDG_CONFIG_HOME` is ignored, per the XDG Base
/// Directory specification. Returns `None` when neither variable can
/// anchor a config directory (persistence then stays disabled).
pub fn config_file_path_from(
    xdg_config_home: Option<OsString>,
    home: Option<OsString>,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_config_home
        && !xdg.is_empty()
    {
        let xdg = PathBuf::from(&xdg);
        if xdg.is_absolute() {
            return Some(xdg.join("fgcommit").join(STORE_FILE_NAME));
        }
    }
    let home = home.filter(|home| !home.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".config")
            .join("fgcommit")
            .join(STORE_FILE_NAME),
    )
}

/// Store file for the current environment; `None` disables persistence.
pub fn config_file_path() -> Option<PathBuf> {
    config_file_path_from(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

#[cfg(test)]
mod tests {
    use super::{RepositoryStore, config_file_path_from, quarantine};
    use std::ffi::OsString;

    fn sample_store() -> RepositoryStore {
        RepositoryStore {
            version: super::STORE_VERSION,
            right_panel: super::RightPanel::Repositories.as_str().to_string(),
            active: Some("/home/user/project".to_string()),
            repositories: vec![
                "/home/user/project".to_string(),
                "/home/user/notes".to_string(),
            ],
            remote_credentials: Vec::new(),
        }
    }

    #[test]
    fn v1_store_migrates_sidebar_open_to_repositories_panel() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let path = dir.path().join("repositories.json");
        std::fs::write(
            &path,
            r#"{"version":1,"sidebar_open":true,"active":"/a","repositories":["/a","/b"]}"#,
        )
        .expect("write must work");
        let loaded = RepositoryStore::load_from(&path)
            .expect("v1 load must migrate")
            .expect("file must exist");
        assert_eq!(loaded.version, super::STORE_VERSION);
        assert_eq!(loaded.right_panel_open(), super::RightPanel::Repositories);
        assert_eq!(loaded.active.as_deref(), Some("/a"));
        assert_eq!(
            loaded.repositories,
            vec!["/a".to_string(), "/b".to_string()]
        );
        assert!(loaded.remote_credentials.is_empty());
    }

    #[test]
    fn v1_store_with_sidebar_closed_migrates_to_no_panel() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let path = dir.path().join("repositories.json");
        std::fs::write(
            &path,
            r#"{"version":1,"sidebar_open":false,"active":null,"repositories":[]}"#,
        )
        .expect("write must work");
        let loaded = RepositoryStore::load_from(&path)
            .expect("v1 load must migrate")
            .expect("file must exist");
        assert_eq!(loaded.right_panel_open(), super::RightPanel::None);
    }

    #[test]
    fn credential_preferences_round_trip_without_secrets() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let path = dir.path().join("repositories.json");
        let mut store = sample_store();
        store
            .remote_credentials
            .push(crate::git::remote::RemoteCredentialPreference {
                repo: "/home/user/project".to_string(),
                remote: "origin".to_string(),
                username: Some("octocat".to_string()),
                auth_kind: "ssh-key".to_string(),
                ssh_key_path: Some("/home/user/.ssh/id_ed25519".to_string()),
            });
        RepositoryStore::save_to(&path, &store).expect("save must work");
        let raw = std::fs::read_to_string(&path).expect("raw store must read");
        assert!(!raw.contains("password"), "no secret fields may persist");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("metadata must work")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "store file must stay 0600");
        }
        let loaded = RepositoryStore::load_from(&path)
            .expect("load must work")
            .expect("file must exist");
        let pref = loaded
            .remote_credentials
            .iter()
            .find(|p| p.repo == "/home/user/project" && p.remote == "origin")
            .expect("preference must load");
        assert_eq!(pref.username.as_deref(), Some("octocat"));
        assert_eq!(pref.auth_kind, "ssh-key");
        assert_eq!(
            pref.ssh_key_path.as_deref(),
            Some("/home/user/.ssh/id_ed25519")
        );
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let path = dir.path().join("fgcommit").join("repositories.json");
        let store = sample_store();
        RepositoryStore::save_to(&path, &store).expect("save must work");
        let loaded = RepositoryStore::load_from(&path)
            .expect("load must work")
            .expect("file must exist after save");
        assert_eq!(loaded, store);
    }

    #[test]
    fn missing_file_loads_as_none() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let path = dir.path().join("repositories.json");
        let loaded = RepositoryStore::load_from(&path).expect("missing file must not error");
        assert!(loaded.is_none());
    }

    #[test]
    fn corrupt_file_is_an_error_and_can_be_quarantined() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let path = dir.path().join("repositories.json");
        std::fs::write(&path, "not json").expect("write must work");
        assert!(RepositoryStore::load_from(&path).is_err());
        let backup = quarantine(&path).expect("quarantine must work");
        assert!(backup.exists());
        assert!(!path.exists());
    }

    #[test]
    fn unsupported_version_is_an_error() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let path = dir.path().join("repositories.json");
        let mut store = sample_store();
        store.version = 99;
        let serialized = serde_json::to_string(&store).expect("serialize must work");
        std::fs::write(&path, serialized).expect("write must work");
        assert!(RepositoryStore::load_from(&path).is_err());
    }

    #[test]
    fn load_dedupes_and_drops_empty_entries() {
        let dir = tempfile::tempdir().expect("test tempdir must be creatable");
        let path = dir.path().join("repositories.json");
        let store = RepositoryStore {
            repositories: vec![
                String::new(),
                "/a".to_string(),
                "/a".to_string(),
                "/b".to_string(),
            ],
            ..sample_store()
        };
        let serialized = serde_json::to_string(&store).expect("serialize must work");
        std::fs::write(&path, serialized).expect("write must work");
        let loaded = RepositoryStore::load_from(&path)
            .expect("load must work")
            .expect("file must exist");
        assert_eq!(
            loaded.repositories,
            vec!["/a".to_string(), "/b".to_string()]
        );
    }

    #[test]
    fn xdg_config_home_wins_when_absolute() {
        let resolved = config_file_path_from(
            Some(OsString::from("/xdg")),
            Some(OsString::from("/home/user")),
        );
        assert_eq!(
            resolved,
            Some(std::path::PathBuf::from("/xdg/fgcommit/repositories.json"))
        );
    }

    #[test]
    fn relative_xdg_config_home_is_ignored() {
        let resolved = config_file_path_from(
            Some(OsString::from("relative/xdg")),
            Some(OsString::from("/home/user")),
        );
        assert_eq!(
            resolved,
            Some(std::path::PathBuf::from(
                "/home/user/.config/fgcommit/repositories.json"
            ))
        );
    }

    #[test]
    fn no_environment_means_no_persistence() {
        assert!(config_file_path_from(None, None).is_none());
        assert!(config_file_path_from(Some(OsString::new()), Some(OsString::new())).is_none());
    }
}
