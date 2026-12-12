//! FGCommit — a VS Code Source Control style Git commit GUI.
//!
//! Pure Rust + GPUI (raw `gpui`/`gpui_platform`, no component library).
//! All git operations go through `git2` (libgit2); the system `git`
//! binary is never invoked.

mod app;
// The git layer is shared unchanged with the iced implementation; the
// foundation skeleton calls only the status/discovery entry points, so
// its remaining operations (used by later panels) would otherwise warn
// as unused here. The allowance lives at this declaration so `src/git/`
// stays byte-identical.
#[allow(unused_imports, dead_code)]
mod git;
mod theme;
mod widgets;

/// Application entry point.
///
/// Logging failures are intentionally ignored (there is nothing useful to do
/// with them at startup).
pub fn main() {
    let _ = env_logger::try_init();
    log::info!("FGCommit starting");
    app::run()
}
