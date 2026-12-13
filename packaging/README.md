# Packaging

The desktop entry and icons are shared by every package format. They live in
`packaging/common/` and `assets/` and are installed byte-identically by each
package:

| File | Installed as |
| --- | --- |
| `packaging/common/fgcommit.desktop` | `/usr/share/applications/fgcommit.desktop` |
| `packaging/common/fgcommit.svg` | `/usr/share/icons/hicolor/scalable/apps/fgcommit.svg` |
| `assets/fgcommit.png` | `/usr/share/icons/hicolor/256x256/apps/fgcommit.png` |

`Exec`, `TryExec`, `Icon` and `StartupWMClass` are always `fgcommit`.
Packages must not ship their own copy of these files; reference the shared
paths instead. The release workflow validates the desktop entry before
building and verifies that both the Arch and Debian packages contain it.

## Arch Linux

Build and install from the checked-out repository:

```sh
cd packaging/arch
makepkg -si
```

`fgcommit.desktop`, `fgcommit.svg` and `fgcommit.png` in `packaging/arch` are
symlinks into `packaging/common/` and `assets/`, so `makepkg` picks up the
shared files. `packaging/arch-bin` repackages the release asset produced from
`packaging/arch`, which means it inherits the same desktop metadata.

## Debian

`dpkg-buildpackage` only accepts a `debian/` directory at the root of the
source tree, so `packaging/debian/build.sh` assembles a temporary copy under
`target/debian-package/fgcommit/`, adds `packaging/debian/debian/` to it and
builds there. Files are copied from the working tree, so uncommitted and
untracked (but not ignored) files are included; `target/` and `.git/` are not.

```sh
./packaging/debian/build.sh
```

The resulting package is written to `target/debian-package/`:

```sh
sudo apt install ./target/debian-package/fgcommit_0.1.0_amd64.deb
```

The build needs Debian (or a Debian container) with `dpkg-buildpackage`,
debhelper and the X11/Wayland development headers. `packaging/debian/debian/control`
lists the build dependencies; CI builds the release package in a
`debian:trixie` container with a rustup-managed Rust toolchain, because the
crate requires Rust 1.100+ (`rust-version` in `Cargo.toml`; gpui-macros 0.3.0
needs the `str::trim_prefix` stabilization from 1.100) while trixie ships an
older compiler. Local Debian builds with an older system rustc need the same
rustup route; Arch's rolling cargo already satisfies the requirement.

## Releasing

Update the version in all of these places, then push a `v<version>` tag:

1. `Cargo.toml`
2. `packaging/arch/PKGBUILD`
3. `packaging/arch-bin/PKGBUILD`
4. `packaging/debian/debian/changelog`

The release workflow refuses to build when the tag and these files disagree.
