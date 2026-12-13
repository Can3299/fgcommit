//! Commit message handling: cleanup modes, sign-off trailers and the
//! configured commit template.
//!
//! The semantics mirror `git commit` (`commit.cleanup`): `whitespace`
//! trims trailing whitespace and collapses blank runs, `strip` also drops
//! comment lines, `scissors` drops everything from the scissors line on,
//! and `verbatim` leaves the message untouched. `default` behaves as
//! `strip` for messages composed in this GUI (there is no editor round
//! trip, matching `git commit -m`).

use anyhow::{Context, Result};
use std::path::Path;

/// How a commit message is cleaned before it is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupMode {
    Verbatim,
    Whitespace,
    Strip,
    Scissors,
    Default,
}

impl CleanupMode {
    /// Parse a `commit.cleanup` config value (unknown values fall back to
    /// `Default`, mirroring git's tolerance for hand-edited configs).
    pub fn from_config(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some("verbatim") => CleanupMode::Verbatim,
            Some("whitespace") => CleanupMode::Whitespace,
            Some("strip") => CleanupMode::Strip,
            Some("scissors") => CleanupMode::Scissors,
            _ => CleanupMode::Default,
        }
    }

    pub fn strips_comments(self) -> bool {
        matches!(
            self,
            CleanupMode::Strip | CleanupMode::Scissors | CleanupMode::Default
        )
    }

    pub fn cuts_scissors(self) -> bool {
        matches!(self, CleanupMode::Scissors)
    }
}

/// The editor scissors line: everything from here down is discarded by
/// the `scissors` cleanup mode. The marker is preceded by the comment
/// character at render time.
pub const SCISSORS_MARKER: &str = "------------------------ >8 ------------------------";

fn scissors_line(comment_char: u8) -> String {
    format!("{} {}", comment_char as char, SCISSORS_MARKER)
}

/// Apply `mode` to `message`. `comment_char` is the configured
/// `core.commentChar` (usually `b'#'`).
pub fn cleanup_message(message: &str, mode: CleanupMode, comment_char: u8) -> String {
    if mode == CleanupMode::Verbatim {
        return message.to_string();
    }
    let owned: String;
    let text: &str = if mode.cuts_scissors() {
        let marker = scissors_line(comment_char);
        if message.lines().any(|line| line == marker) {
            let kept: Vec<&str> = message.lines().take_while(|line| *line != marker).collect();
            owned = kept.join("\n");
            &owned
        } else {
            message
        }
    } else {
        message
    };
    whitespace_pass(text, mode.strips_comments(), comment_char)
}

/// Trailing-whitespace trimming, blank-run collapsing and (optionally)
/// comment-line removal. The result ends with exactly one newline when
/// non-empty.
fn whitespace_pass(message: &str, strip_comments: bool, comment_char: u8) -> String {
    let comment = comment_char as char;
    let mut out: Vec<String> = Vec::new();
    let mut pending_blank = false;
    for raw_line in message.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if strip_comments && line.starts_with(comment) {
            continue;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            // Remember at most one blank separator, and never lead with
            // one: leading blank lines are dropped.
            if !out.is_empty() {
                pending_blank = true;
            }
            continue;
        }
        if pending_blank {
            out.push(String::new());
            pending_blank = false;
        }
        out.push(trimmed.to_string());
    }
    if out.is_empty() {
        return String::new();
    }
    let mut cleaned = out.join("\n");
    cleaned.push('\n');
    cleaned
}

/// Append a `Signed-off-by:` trailer unless the exact trailer already
/// exists. Existing trailer blocks gain the new line directly; other
/// messages get the trailer in its own paragraph, matching `git commit
/// -s`.
pub fn append_signoff(message: &str, name: &str, email: &str) -> String {
    let trailer = format!("Signed-off-by: {name} <{email}>");
    let body = message.trim_end();
    if body.lines().any(|line| line.trim() == trailer) {
        let mut kept = body.to_string();
        kept.push('\n');
        return kept;
    }
    if body.is_empty() {
        return format!("{trailer}\n");
    }
    let last_paragraph_is_trailers = {
        let mut all_trailers = true;
        let mut saw_line = false;
        for line in body.rsplit('\n') {
            if line.trim().is_empty() {
                break;
            }
            saw_line = true;
            if !looks_like_trailer(line) {
                all_trailers = false;
                break;
            }
        }
        saw_line && all_trailers
    };
    if last_paragraph_is_trailers {
        format!("{body}\n{trailer}\n")
    } else {
        format!("{body}\n\n{trailer}\n")
    }
}

/// A trailer line is `Token: value` with a token of alphanumerics and
/// dashes and no leading whitespace.
fn looks_like_trailer(line: &str) -> bool {
    if line.starts_with(|c: char| c.is_whitespace()) {
        return false;
    }
    match line.split_once(": ") {
        Some((token, value)) => {
            !token.is_empty()
                && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                && !value.trim().is_empty()
        }
        None => false,
    }
}

/// Load the configured commit template (`commit.template`), if any.
///
/// Relative paths resolve against the repository workdir (the GUI's
/// working directory), `~/` expands against `$HOME`. Comment lines are
/// kept in the returned text; splitting them off for editor prefill is
/// [`split_title_body`]'s job.
pub fn load_commit_template(repo_path: &Path) -> Result<Option<String>> {
    let repo = git2::Repository::open(repo_path)
        .with_context(|| format!("failed to open repository at {}", repo_path.display()))?;
    let Some(configured) = crate::git::config_string(&repo, "commit.template") else {
        return Ok(None);
    };
    let configured = configured.trim();
    if configured.is_empty() {
        return Ok(None);
    }
    let path = crate::git::expand_home(Path::new(configured));
    let path = if path.is_absolute() {
        path
    } else {
        repo_path.join(path)
    };
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read commit template {}", path.display()))?;
    Ok(Some(content))
}

/// Split a message into title (first non-comment, non-blank line) and
/// body (the rest, comment-stripped and trimmed). Used to prefill the
/// title/body editors from a template or an existing commit message.
pub fn split_title_body(message: &str) -> (String, String) {
    let kept: Vec<&str> = message
        .lines()
        .filter(|line| !line.starts_with('#'))
        .collect();
    let joined = kept.join("\n");
    split_message(&joined)
}

/// Split a stored message into title and body at the first blank line
/// boundary: the first line is the title, everything after it (trimmed)
/// is the body.
pub fn split_message(message: &str) -> (String, String) {
    let mut lines = message.lines();
    let title = lines.next().unwrap_or("").trim().to_string();
    let body = lines.collect::<Vec<_>>().join("\n").trim().to_string();
    (title, body)
}

#[cfg(test)]
mod tests {
    use super::{
        CleanupMode, append_signoff, cleanup_message, looks_like_trailer, split_message,
        split_title_body,
    };

    #[test]
    fn strip_removes_comments_and_collapses_blanks() {
        let out = cleanup_message(
            "Title  \n\n\n# comment\nBody\t\n\n\n",
            CleanupMode::Strip,
            b'#',
        );
        assert_eq!(out, "Title\n\nBody\n");
    }

    #[test]
    fn whitespace_keeps_comment_lines() {
        let out = cleanup_message(
            "Title\n# not a comment here\n",
            CleanupMode::Whitespace,
            b'#',
        );
        assert_eq!(out, "Title\n# not a comment here\n");
    }

    #[test]
    fn verbatim_is_untouched() {
        let raw = "Title  \n\n# keep me\n\n";
        assert_eq!(cleanup_message(raw, CleanupMode::Verbatim, b'#'), raw);
    }

    #[test]
    fn scissors_cuts_everything_below_the_marker() {
        let msg =
            "Title\n\nBody\n# ------------------------ >8 ------------------------\nignored\n";
        let out = cleanup_message(msg, CleanupMode::Scissors, b'#');
        assert_eq!(out, "Title\n\nBody\n");
    }

    #[test]
    fn custom_comment_char_is_honored() {
        let out = cleanup_message("Title\n; drop\n# keep\n", CleanupMode::Strip, b';');
        assert_eq!(out, "Title\n# keep\n");
    }

    #[test]
    fn signoff_appends_own_paragraph_to_plain_message() {
        let out = append_signoff("Title\n", "Ada Lovelace", "ada@example.com");
        assert_eq!(
            out,
            "Title\n\nSigned-off-by: Ada Lovelace <ada@example.com>\n"
        );
    }

    #[test]
    fn signoff_joins_existing_trailer_block_and_dedupes() {
        let msg = "Title\n\nReviewed-by: Bob <bob@example.com>\n";
        let out = append_signoff(msg, "Ada Lovelace", "ada@example.com");
        assert_eq!(
            out,
            "Title\n\nReviewed-by: Bob <bob@example.com>\nSigned-off-by: Ada Lovelace <ada@example.com>\n"
        );
        let again = append_signoff(&out, "Ada Lovelace", "ada@example.com");
        assert_eq!(again, out);
    }

    #[test]
    fn trailer_detection_rejects_prose() {
        assert!(looks_like_trailer("Reviewed-by: Bob <bob@example.com>"));
        assert!(!looks_like_trailer("Some prose with: a colon"));
        // A lone "Fix: ..." paragraph has a valid token shape, so it
        // reads as a trailer block; that mirrors how git's trailer
        // parser treats the last block.
        assert!(looks_like_trailer("Fix: the thing broke"));
    }

    #[test]
    fn split_title_body_skips_comments() {
        let (title, body) = split_title_body("# guidance\nSubject here\n# more\n\nBody text\n");
        assert_eq!(title, "Subject here");
        assert_eq!(body, "Body text");
    }

    #[test]
    fn split_message_handles_title_only() {
        assert_eq!(
            split_message("Only title\n"),
            ("Only title".to_string(), String::new())
        );
    }

    #[test]
    fn cleanup_mode_parsing_falls_back_to_default() {
        assert_eq!(
            CleanupMode::from_config(Some("scissors")),
            CleanupMode::Scissors
        );
        assert_eq!(
            CleanupMode::from_config(Some("bogus")),
            CleanupMode::Default
        );
        assert_eq!(CleanupMode::from_config(None), CleanupMode::Default);
    }
}
