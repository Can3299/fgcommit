#!/bin/sh
# Build the Debian package from the current worktree.
#
# dpkg-buildpackage requires a debian/ directory at the root of the source
# tree, so this script assembles a temporary copy under
# target/debian-package/fgcommit/ and builds there. Files come from the
# working tree (uncommitted edits and untracked non-ignored files included);
# the packaging description comes from packaging/debian/debian/.
#
# Usage: packaging/debian/build.sh
# Output: target/debian-package/fgcommit_<version>_<architecture>.deb
set -eu

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_dir=$(CDPATH= cd -- "$script_dir/../.." && pwd)
build_root="${DEBIAN_BUILD_ROOT:-$repo_dir/target/debian-package}"
source_dir="$build_root/fgcommit"

if ! command -v dpkg-buildpackage >/dev/null 2>&1; then
  echo "error: dpkg-buildpackage not found" >&2
  echo "run this script on Debian or inside a Debian container" >&2
  exit 1
fi

rm -rf "$build_root"
mkdir -p "$source_dir"

# Copy tracked and untracked-but-not-ignored files from the worktree, so no
# commit or staging is required before building. Ignored paths such as
# target/ and .git/ stay out of the source copy. Git may be run from a
# container with a different ownership than the checkout, so mark the repo
# as safe explicitly and fail if the file list cannot be produced.
file_list="$build_root/files.list"
git -C "$repo_dir" -c safe.directory="$repo_dir" ls-files -z \
  --cached --others --exclude-standard > "$file_list"
tar -C "$repo_dir" --null -T "$file_list" -cf - \
  | tar -C "$source_dir" -xf -

# dpkg-buildpackage only looks for debian/ in the source root.
cp -R "$script_dir/debian" "$source_dir/debian"

cd "$source_dir"
dpkg-buildpackage -us -uc -b

echo
echo "Debian package written to $build_root:"
ls -1 "$build_root"/fgcommit_*.deb
