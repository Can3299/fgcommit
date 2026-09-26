# AGENTS.md — fgcommit

Git commit GUI: pure Rust + iced 0.14, all git via `git2` (libgit2). Never shell out to the system `git` binary.

## Verify (in this order)

```sh
cargo fmt --check
cargo clippy --all-targets   # must be zero warnings
cargo test
cargo build
```

The GUI needs a display server; verify logic via tests, do not try to launch the window headless.

## Layout

- `src/main.rs` — entry only; declares `mod app; mod git; mod ui`. **Binary-only crate, no lib target**: new tests go in `#[cfg(test)]` modules inside `src/` (see `git/workflow_tests.rs`, `git/history.rs` tests), not in `tests/`.
- `src/app/mod.rs` — Elm `Message` / `update` → `Task` / `view` / `subscription` / `theme`. `src/app/state.rs` — `AppState`, `DiffTab`, `HistoricCommitView`. `src/app/styles.rs` — entire dark-theme design system; add new widget styles here, not inline.
- `src/git/` — one file per operation (`status`, `stage`, `commit`, `diff`, `history`, `repository`). Every function returns `anyhow::Result`; typed errors live in `GitError` (`git/mod.rs`).
- `src/ui/` — pure view functions. `diff_viewer::diff_row` is `pub(crate)` and reused by `commit_detail.rs`.

## Language & production quality

- **English only, production-ready**: all code, comments, docs, commit messages, CLI output, logs, error messages, and GUI strings must be written in clear, professional English. No Turkish, no placeholder / lorem text, no TODOs or debug wording in user-facing output.

## Hard constraints

- **No `unwrap()` / `expect()` / `panic!()` in app code** (grep before finishing). `unwrap_or` / `unwrap_or_else` are fine. Tests may use `expect`.
- **No `unwrap_or(None)`-style shortcuts on `JoinHandle`s** — match explicitly and log.
- Diff streaming: always go through `git::diff::diff_lines_from` (bounded at `MAX_DIFF_LINES`, full-context via `FULL_DIFF_CONTEXT` so the UI can collapse gaps client-side). Never load whole files except the capped editor path (`MAX_FILE_BYTES`).
- `Message` and everything it carries must be `Clone + Debug` (holds across `Task::perform` + `spawn_blocking`).

## API quirks already hit (don't regress)

- iced 0.14: `Task`, not `Command`; `text_editor(...).on_action(...)`; polling via `iced::time::every` in `subscription`; theme is `Theme::Dark` + custom style fns.
- git2 0.21: `StatusEntry::path()` returns `Result`, not `Option`; there is no `StatusOptions::sort_by` (use `sort_case_sensitively`); `Diff::foreach` takes 4 callbacks and `HunkCb` takes 2 args; root-commit "old tree" is built with `treebuilder(None)`.
- Two `&mut` foreach closures cannot share `Vec`/counters — the codebase uses `RefCell`/`Cell` (see `diff_lines_from`); follow that pattern.
- Historic diffs use `diff_tree_to_tree` (never the workdir); merge commits diff against first parent.
- Deps via `cargo add` (versions pinned in `Cargo.toml`); `tempfile` is dev-only for fixture repos built with `git2` itself.
