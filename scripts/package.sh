#!/usr/bin/env bash
# Build the program and pack it as target/dist/clawmesh-<target>.tar.gz.
#
#   scripts/package.sh [target]     the default is this computer
#   scripts/package.sh --version    print the version only
set -euo pipefail
cd "$(dirname "$0")/.."

version=$(cargo pkgid | sed 's/.*[#@]//')
if [ "${1:-}" = --version ]; then
  echo "$version"
  exit
fi
target=${1:-$(rustc -vV | sed -n 's/^host: //p')}

cargo build --release --locked --target "$target"

dir="target/dist/clawmesh-$version-$target"
rm -rf "$dir"
mkdir -p "$dir"
cp "target/$target/release/clawmesh" CHANGELOG.md "$dir"
case $target in *linux*) cp deploy/clawmesh.service "$dir" ;; esac

# The licenses of what is compiled in want their text to come along.
registry="${CARGO_HOME:-$HOME/.cargo}/registry/src"
{
  echo "ClawMesh contains the Rust standard library (MIT OR Apache-2.0), on Linux also musl (MIT), and:"
  cargo tree --locked --edges normal --target "$target" --prefix none --format '{p}|{l}' | sed 's/ (\*)$//' | sort -u |
    while IFS='|' read -r package license; do
      read -r name number _ <<<"$package"
      [ "$name" != clawmesh ] || continue
      printf '\n==== %s %s: %s\n' "$name" "$number" "$license"
      find "$registry"/*/"$name-${number#v}" -maxdepth 1 -type f \
        \( -iname 'licen[sc]e*' -o -iname 'copying*' -o -iname 'notice*' \) -exec cat {} +
    done
} >"$dir/THIRD-PARTY-LICENSES.txt"

tar -C target/dist -czf "target/dist/clawmesh-$target.tar.gz" "$(basename "$dir")"
rm -rf "$dir"
ls -lh "target/dist/clawmesh-$target.tar.gz"
