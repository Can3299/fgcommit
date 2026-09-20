# FGCommit — Git Commit GUI

A VS Code Source Control style Git commit GUI written in pure Rust + Iced.
All Git operations go through `git2` (libgit2); the system `git` binary is
never invoked.

## Run

```sh
cargo run
```

The app opens the repository containing the current working directory.
Use **Open repo...** to switch to another repository.

## Layout

- **Top left:** commit title (required), extended description editor,
  Commit / Discard-all buttons.
- **Bottom left:** change list with M/A/D/R/U badges, per-file
  Stage / Unstage buttons, Refresh, Stage all / Unstage all.
- **Right:** closable tabs showing the diff (green/red rows with line
  numbers) plus a collapsible file editor with Save.

Status is polled every 2 seconds; diffs run on background threads and are
cached per file.

## Checks

```sh
cargo fmt --check
cargo clippy --all-targets
cargo test
```
