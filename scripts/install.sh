#!/bin/sh
# Install or update ClawMesh for this user, on macOS or Linux:
#
#   curl -fsSL https://github.com/nzmcno/AgentMesh/releases/latest/download/install.sh | sh
#
# It downloads the program for this computer from the same place, compares its
# checksum and puts it into ~/.local/bin. Nothing else is changed or started.
#
#   CLAWMESH_VERSION=0.2.0          another version than the latest
#   CLAWMESH_INSTALL_DIR=/some/bin  another folder
set -eu

fail() {
  echo "error: $*" >&2
  exit 1
}

# All in a function, so that half a download of this file does nothing.
main() {
  case "$(uname -s)" in
    Darwin) system=apple-darwin ;;
    Linux) system=unknown-linux-musl ;;
    *) fail "there is no program for $(uname -s); on Windows use WSL" ;;
  esac
  case "$(uname -m)" in
    arm64 | aarch64) machine=aarch64 ;;
    x86_64 | amd64)
      machine=x86_64
      # A shell for Intel on a Mac with Apple's processor.
      if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then machine=aarch64; fi
      ;;
    *) fail "there is no program for the processor $(uname -m); it has to be a 64-bit system" ;;
  esac
  file="clawmesh-$machine-$system.tar.gz"

  releases=https://github.com/nzmcno/AgentMesh/releases
  if [ -n "${CLAWMESH_VERSION:-}" ]; then
    url="$releases/download/v${CLAWMESH_VERSION#v}"
  else
    url="$releases/latest/download"
  fi
  url=${CLAWMESH_DOWNLOAD_URL:-$url}
  bin=${CLAWMESH_INSTALL_DIR:-$HOME/.local/bin}

  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  trap 'exit 1' HUP INT TERM
  for name in "$file" SHA256SUMS; do
    curl -fsSL --retry 3 --proto '=https,file' -o "$tmp/$name" "$url/$name" || fail "cannot download $url/$name"
  done

  expected=$(awk -v file="$file" '$2 == file { print $1 }' "$tmp/SHA256SUMS")
  if command -v sha256sum >/dev/null; then
    actual=$(sha256sum <"$tmp/$file")
  else
    actual=$(shasum -a 256 <"$tmp/$file")
  fi
  [ -n "$expected" ] && [ "${actual%% *}" = "$expected" ] || fail "the checksum of $file is wrong, nothing was installed"

  tar -xzf "$tmp/$file" -C "$tmp"
  mkdir -p "$bin"
  # First beside the old program and then in its place, because a program that
  # runs cannot be written to.
  cp "$tmp"/clawmesh-*/clawmesh "$bin/.clawmesh.new"
  chmod 755 "$bin/.clawmesh.new"
  mv -f "$bin/.clawmesh.new" "$bin/clawmesh"

  echo "installed $("$bin/clawmesh" --version) in $bin"
  case ":$PATH:" in
    *":$bin:"*) ;;
    *) echo "This folder is not in your PATH. Add it, or write $bin/clawmesh" ;;
  esac
}

main "$@"
