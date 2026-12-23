#!/bin/sh
# Verify that a release tag matches every version location in the repository.
# Usage: packaging/check-versions.sh v<version>
set -eu

tag="${1:-}"
case "$tag" in
  v[0-9]*) ;;
  *)
    echo "error: release tag must look like v<version> (got '$tag')" >&2
    exit 1
    ;;
esac
version="${tag#v}"

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_dir=$(CDPATH= cd -- "$script_dir/.." && pwd)
cd "$repo_dir"

cargo_ver=$(awk -F'"' '
  /^\[package\]$/ { in_package = 1; next }
  /^\[/ { in_package = 0 }
  in_package && /^version = / { print $2; exit }
' Cargo.toml)
lock_ver=$(awk '
  /^name = "fgcommit"$/ { found = 1; next }
  found && /^version = / { gsub(/^version = "|"$/, ""); print; exit }
' Cargo.lock)
pkg_ver=$(sed -n 's/^pkgver=//p' packaging/arch/PKGBUILD | head -n 1)
bin_ver=$(sed -n 's/^pkgver=//p' packaging/arch-bin/PKGBUILD | head -n 1)
deb_ver=$(sed -n '1s/^fgcommit (\([^)]*\)).*/\1/p' packaging/debian/debian/changelog)

echo "tag=$tag cargo=$cargo_ver lock=$lock_ver pkgbuild=$pkg_ver arch-bin=$bin_ver debian=$deb_ver"

status=0
check() {
  if [ "$2" != "$version" ]; then
    echo "error: $1 ($2) does not match release tag $tag ($version)" >&2
    status=1
  fi
}

check Cargo.toml "$cargo_ver"
check Cargo.lock "$lock_ver"
check packaging/arch/PKGBUILD "$pkg_ver"
check packaging/arch-bin/PKGBUILD "$bin_ver"
check packaging/debian/debian/changelog "$deb_ver"

if [ "$status" -ne 0 ]; then
  exit 1
fi

echo "Release metadata matches $tag"
