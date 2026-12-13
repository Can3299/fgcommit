# AGENTS.md — fgcommit

Git commit GUI: pure Rust + GPUI 0.3 (`gpui` + `gpui_platform`, raw GPUI only, no gpui-component), all git via `git2` (libgit2). Never shell out to the system `git` binary.

## Verify (in this order)

```sh
cargo fmt --check
cargo clippy --all-targets   # must be zero warnings
cargo test
cargo build
```

The GUI needs a display server; verify logic via tests, do not try to launch the window headless.

## Layout

- `src/main.rs` — entry only; declares `mod app; mod git; mod theme; mod widgets`. **Binary-only crate, no lib target**: new tests go in `#[cfg(test)]` modules inside `src/` (see `git/workflow_tests.rs`, `git/history.rs` tests), not in `tests/`.
- `src/app/mod.rs` — GPUI root entity (`AppView`): window setup, header/repo bar, polling loop, background git tasks. `src/app/state.rs` — `AppState`, `DiffTab`, `HistoricCommitView` (framework-agnostic model; no GPUI types beyond `Point<Pixels>` cursors).
- `src/theme.rs` — entire dark-theme design system (colors, radii, spacing, text sizes as GPUI-typed tokens); add new widget styles here, not inline.
- `src/git/` — one file per operation (`status`, `stage`, `commit`, `diff`, `history`, `repository`). Every function returns `anyhow::Result`; typed errors live in `GitError` (`git/mod.rs`).
- `src/widgets/text_field.rs` — production single-line text field: pure `TextState` logic (grapheme-aware caret/selection/scroll) plus the GPUI entity/element wiring keyboard, clipboard, focus and IME; also used as the inline diff row editors. `src/widgets/text_area.rs` — multi-line commit-body editor (`MultiLineState` + GPUI entity).
- `src/app/diff_view.rs` — read-only/inline diff layout logic (`collapse_diff_lines`, `build_inline_items`) shared by working-copy tabs and the historic view.

## Language & production quality

- **English only, production-ready**: all code, comments, docs, commit messages, CLI output, logs, error messages, and GUI strings must be written in clear, professional English. No Turkish, no placeholder / lorem text, no TODOs or debug wording in user-facing output.

## Hard constraints

- **No `unwrap()` / `expect()` / `panic!()` in app code** (grep before finishing). `unwrap_or` / `unwrap_or_else` are fine. Tests may use `expect`.
- **No `unwrap_or(None)`-style shortcuts on `JoinHandle`s** — match explicitly and log.
- Diff streaming: always go through `git::diff::diff_lines_from` (bounded at `MAX_DIFF_LINES`, full-context via `FULL_DIFF_CONTEXT` so the UI can collapse gaps client-side). Never load whole files except the capped editor path (`MAX_FILE_BYTES`).
- Background results crossing to the UI thread must be `Send` and matched explicitly in the entity update (holds across `background_spawn` + foreground `spawn`).

## API quirks already hit (don't regress)

- GPUI 0.3: boot via `gpui_platform::application()`; background work via `cx.background_spawn(...)` awaited in a foreground `cx.spawn` (keep the `Task` handle in the entity or detach deliberately); polling via `cx.background_executor().timer(...)` in a spawned loop; text input via `EntityInputHandler` (UTF-16 ranges) with actions bound in `text_field::init`. Requires Rust 1.100+ (`rust-version` in Cargo.toml): `gpui-macros` 0.3.0 uses `str::trim_prefix`, stabilized in 1.100.
- git2 0.21: `StatusEntry::path()` returns `Result`, not `Option`; there is no `StatusOptions::sort_by` (use `sort_case_sensitively`); `Diff::foreach` takes 4 callbacks and `HunkCb` takes 2 args; root-commit "old tree" is built with `treebuilder(None)`.
- Two `&mut` foreach closures cannot share `Vec`/counters — the codebase uses `RefCell`/`Cell` (see `diff_lines_from`); follow that pattern.
- Historic diffs use `diff_tree_to_tree` (never the workdir); merge commits diff against first parent.
- Deps via `cargo add` (versions pinned in `Cargo.toml`); `tempfile` is dev-only for fixture repos built with `git2` itself.
