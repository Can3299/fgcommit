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
- Linux system libraries for building GPUI: `libxcb`, `libxkbcommon` and
  `libxkbcommon-x11` (headers/`pkg-config`), Wayland and zlib development
  packages. At runtime the binary links `libxcb`/`libxkbcommon`/`zlib`
  directly and dlopens `libvulkan.so.1`, `libwayland-client`/`-egl` and
  `libEGL` (see `packaging/` for the exact package dependencies).

## Run

```sh
cargo run
```

The app opens the repository containing the current working directory.
Use **Open repo...** to switch to another repository.

## Install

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

The whole left column scrolls as one page. Status is polled every 2 seconds; diffs run on background threads and are
cached per file.

## Checks

```sh
cargo fmt --check
cargo clippy --all-targets
cargo test
```
