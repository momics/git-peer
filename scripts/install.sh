#!/bin/sh
set -eu

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
binary=${1:-"$script_dir/git-peer"}
bindir=${GIT_PEER_BIN_DIR:-"$HOME/.local/bin"}

case "$bindir" in
    /*) ;;
    *) printf '%s\n' 'GIT_PEER_BIN_DIR must be an absolute path.' >&2; exit 1 ;;
esac
if [ "$#" -eq 0 ] && [ ! -f "$binary" ] && [ -f "$script_dir/../Cargo.toml" ]; then
    command -v cargo >/dev/null || { echo "Install Rust or use a prebuilt release archive." >&2; exit 1; }
    root=$(CDPATH= cd -- "$script_dir/.." && pwd)
    (cd "$root" && cargo build --locked --release --target-dir "$root/target")
    binary="$root/target/release/git-peer"
fi
test -f "$binary" || { printf 'Executable missing at %s\n' "$binary" >&2; exit 1; }

mkdir -p "$bindir"
helper="$bindir/git-remote-git+iroh"
if [ -e "$helper" ] || [ -L "$helper" ]; then
    if [ ! -L "$helper" ] || [ "$(readlink "$helper")" != git-peer ]; then
        printf 'Existing Git helper at %s must be moved before installation.\n' "$helper" >&2
        exit 1
    fi
fi
if [ -d "$bindir/git-peer" ]; then
    printf 'A directory already exists at %s/git-peer.\n' "$bindir" >&2
    exit 1
fi

stage=$(mktemp "$bindir/.git-peer.XXXXXXXX")
trap 'rm -f "$stage"' EXIT
install -m 755 "$binary" "$stage"
mv -f "$stage" "$bindir/git-peer"
if [ ! -L "$helper" ]; then
    ln -s git-peer "$helper"
fi
printf 'Installed git-peer and git-remote-git+iroh in %s\n' "$bindir"

case ":${PATH:-}:" in
    *":$bindir:"*) printf 'Run git peer id to see your identity link.\n' ;;
    *) printf 'Add this directory to your PATH before using git peer: %s\n' "$bindir" ;;
esac
