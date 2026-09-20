//! FGCommit — a VS Code Source Control style Git commit GUI.
//!
//! Pure Rust + Iced. All git operations go through `git2` (libgit2); the
//! system `git` binary is never invoked.

mod app;
mod git;
mod ui;

/// Application entry point.
///
/// Logging failures are intentionally ignored (there is nothing useful to do
/// with them at startup), and iced errors are returned to the OS.
pub fn main() -> iced::Result {
    let _ = env_logger::try_init();
    log::info!("FGCommit starting");
    app::run()
}
