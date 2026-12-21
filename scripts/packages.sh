#!/bin/sh
# Lists newer versions of a Rust project's dependencies. Changes nothing (not even Cargo.lock).
#
# Works for any Cargo project or workspace; needs only cargo, awk and network access.
#
#   packages.sh [DIR]     DIR: the project, or any folder inside it (default: current folder)
#
# Set CARGO to use another cargo binary.
set -eu

cargo=${CARGO:-cargo}
dir=${1:-.}
[ -d "$dir" ] || { echo "packages.sh: $dir is not a folder" >&2; exit 2; }

# The workspace's top Cargo.toml, found from DIR the way cargo itself finds it.
manifest=$(cd "$dir" && "$cargo" locate-project --workspace --message-format plain) || exit 1

echo "Checking crates.io for newer versions (nothing is changed)..."
out=$("$cargo" update --manifest-path "$manifest" --dry-run --verbose 2>&1) || { echo "$out" >&2; exit 1; }

# The project's direct dependencies, by package name (renamed ones included). Needs
# Cargo.lock; without one, everything is just reported without the "direct" mark.
direct=$("$cargo" tree --manifest-path "$manifest" --workspace --depth 1 --prefix none \
    -e normal,build,dev --locked --offline 2>/dev/null | awk '{ print $1 }' | sort -u) || direct=

echo "$out" | awk -v direct="$direct" '
BEGIN { n = split(direct, d, "\n"); for (i = 1; i <= n; i++) mine[d[i]] = 1 }
function ver(s) { gsub(/[()v]/, "", s); return s }
$1 == "Updating" && $3 ~ /^v/ {
  upd[++u] = sprintf("  %-24s %s -> %s%s", $2, ver($3), ver($5), mine[$2] ? "   (direct)" : "")
}
$1 == "Unchanged" {
  held[++h] = sprintf("  %-24s %s -> %s%s", $2, ver($3), ver($5),
                      mine[$2] ? "   (direct: change Cargo.toml)" : "   (pinned by another package)")
}
END {
  if (u == 0 && h == 0) { print "\nEverything is at its newest version."; exit }
  if (u > 0) {
    print "\nNewer compatible versions (`cargo update` would take them):"
    for (i = 1; i <= u; i++) print upd[i]
  }
  if (h > 0) {
    print "\nHeld back by a version requirement (newer major version, or pinned):"
    for (i = 1; i <= h; i++) print held[i]
  }
}'
