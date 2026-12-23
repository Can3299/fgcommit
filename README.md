# FGCommit — Git Commit GUI

A VS Code Source Control style Git commit GUI written in pure Rust + GPUI
(raw `gpui`/`gpui_platform`, no component library).
All Git operations go through `git2` (libgit2); the system `git` binary is
never invoked.

## Build requirements

- Rust 1.100 or newer (see `rust-version` in `Cargo.toml`; gpui-macros 0.3.0
  needs the `str::trim_prefix` stabilization from 1.100). Arch's rolling
  cargo satisfies this; on Debian, use a rustup-managed stable toolchain if
  the distro compiler is older.
- Linux system libraries for building GPUI and its system transports:
  `libxcb`, `libxkbcommon` and `libxkbcommon-x11`, FreeType and fontconfig
  (headers/`pkg-config`), Wayland, OpenSSL, libssh2 and zlib development
  packages. At runtime the binary links `libxcb`/`libxkbcommon`/`freetype`/
  `fontconfig`/`zlib` directly and dlopens `libvulkan.so.1`,
  `libwayland-client`/`-egl` and `libEGL` (see `packaging/` for the exact
  package dependencies).

## Run

```sh
cargo run
```

The app opens the repository containing the current working directory,
falling back to the last active repository from the previous session
when the working directory is not inside one. Use **Open repo...** to
add a repository to the sidebar and open it, or click the panel icon to
the right of **Open repo...** to reveal the repositories sidebar on the
right edge of the window. The sidebar lists every added repository as a
monogram box (the project initials); click a box to switch, drag a box
onto another to reorder the list, use the **+** button at the bottom to
add another repository, and right-click a box to remove it from the
list (its files on disk are never changed).
The list, the active repository, and the sidebar visibility persist in
`repositories.json` under your config directory
(`$XDG_CONFIG_HOME/fgcommit/`, or `~/.config/fgcommit/`), so repositories
stay available across restarts. Only the active repository is polled;
switching resets the open diff tabs and the commit draft (a confirmation
is shown first when there is unsaved work). Repositories whose path is
not valid UTF-8 work for the current session but are not persisted.

## Install

Every [GitHub Release](https://github.com/Can3299/fgcommit/releases) publishes
a `SHA256SUMS` file covering all assets, plus
`fgcommit-v<version>-linux-x86_64.tar.gz` with the prebuilt binary, desktop
entry and icons for manual installation.

### Arch Linux

Build and install from the checked-out repository:

```sh
cd packaging/arch
makepkg -si
```

Prefer not to build? Download the `fgcommit-*-x86_64.pkg.tar.zst`
asset from the Releases page and install it directly — no build needed:

```sh
sudo pacman -U fgcommit-0.1.0-1-x86_64.pkg.tar.zst
```

(AUR users can also use the prebuilt `fgcommit-bin` package from
`packaging/arch-bin`, which tracks the same release assets.)

### Debian

Build the package on Debian or inside a Debian container:

```sh
./packaging/debian/build.sh
```

Then install the resulting `fgcommit_*.deb`:

```sh
sudo apt install ./target/debian-package/fgcommit_0.1.0_amd64.deb
```

Release builds are published as `.deb` assets, so downloading and installing
that file works as well. See `packaging/README.md` for the shared desktop
entry and icon policy.

Both packages install the `fgcommit` binary, a desktop entry and icons, so the
app also shows up in the application launcher. Launching it from the menu
opens the repository containing your home directory, or shows a friendly
error with an **Open repo...** button when there is none.

Optional: `xdg-desktop-portal` enables native file picker dialogs.

## Layout

- **Top left:** commit title (required), extended description editor,
  Commit / Discard-all buttons.
- **Bottom left:** change list with M/A/D/R/U badges, per-file
  Stage / Unstage buttons, Refresh, Stage all / Unstage all.
- **Below that:** commit history (50 at a time, Load more) — clicking a
  commit shows its title, description and changed files in the right pane;
  clicking a file opens its diff. "← Back to changes" returns.
- **Right:** closable tabs showing the diff (green/red rows with line
  numbers) plus a collapsible file editor with Save.
- **Far right:** the repositories sidebar (toggle it with the panel icon
  next to **Open repo...**) — one initials box per repository, a **+**
  button pinned at the bottom to add more, persisted across runs.

The whole left column scrolls as one page. Status is polled every 2 seconds; diffs run on background threads and are
cached per file.

## Git capabilities

All Git operations go through `git2` (libgit2); the system `git` binary
is never invoked. FGCommit honors the relevant repository configuration
for the operations below, and fails closed (refusing the operation with
an explanation) when a configured driver cannot be run rather than
silently producing a wrong result.

- **Commits**: index-only commits, initial commits, empty-commit
  rejection, merge commits (an in-progress merge is detected, its
  prepared message is prefilled, both parents are recorded, and the
  merge can be completed or aborted), amend (keeping the original
  author), and soft undo of the last commit (changes stay staged).
- **Conflicts**: conflicted files are badged and listed; commits are
  blocked while conflicts remain. Resolve by editing and staging the
  file, or with *Take ours* / *Take theirs* in the diff pane.
- **Diffs**: Combined (HEAD → workdir), Staged (HEAD → index) and
  Unstaged (index → workdir) modes per tab. Clicking a `+`/`-` sign
  selects individual lines for partial staging ("Stage N selected
  lines"); select every changed line of a block to stage a whole hunk.
- **Message handling**: `commit.cleanup` modes (strip default,
  whitespace, scissors, verbatim) with `core.commentChar`,
  `Signed-off-by:` trailers via the panel toggle, and `commit.template`
  prefill.
- **Hooks**: `pre-commit`, `prepare-commit-msg`, `commit-msg` and
  `post-commit` from `core.hooksPath` or the hooks directory run on
  commits (also for amend and merge completions). A failing
  pre-commit/commit-msg hook blocks the commit with its output shown.
- **Signing**: `commit.gpgsign` with `gpg.format` = `openpgp`, `ssh`
  or `x509`, using `user.signingkey` and the configured
  `gpg.<format>.program`. A per-commit Sign toggle overrides the
  config. If signing is enabled but fails, the commit is aborted —
  never silently left unsigned.
- **Filters / LFS**: `filter` attributes are resolved per path.
  Staging runs the configured clean driver (or `git-lfs clean` for the
  `lfs` driver) and stores the cleaned blob; checkouts and discards
  smudge filtered files back. Long-running `process`-only custom
  drivers (other than LFS, which uses the `git-lfs` clean/smudge
  subcommands) are refused explicitly instead of bypassed.
- **Submodules**: gitlink entries show recorded vs checked-out commits
  and dirty state; staging records the submodule's HEAD pointer.
  Parent-repo discards never delete a submodule's worktree.
- **Paths**: non-UTF-8 path names round-trip through status, diff,
  staging, history and the inline editor (displayed lossily).
- **Detached HEAD**: a banner warns while HEAD is detached, offers
  *Create branch at HEAD*, and commits made there say so.

## Checks

```sh
cargo fmt --check
cargo clippy --all-targets
cargo test
```
