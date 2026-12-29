#!/bin/sh
# Install the latest GitHub release without a Rust toolchain.
set -eu
case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) target=aarch64-apple-darwin ;;
    Darwin-x86_64) target=x86_64-apple-darwin ;;
    Linux-aarch64|Linux-arm64) target=aarch64-unknown-linux-gnu ;;
    Linux-x86_64) target=x86_64-unknown-linux-gnu ;;
    *) echo "No archive for this platform. Build from source instead." >&2; exit 1 ;;
esac
command -v git >/dev/null || { echo "Install Git first." >&2; exit 1; }
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
archive="git-peer-$target.tar.gz"
base=https://github.com/momics/git-peer/releases/latest/download
curl -fsSL "$base/$archive" -o "$archive" || {
    echo 'Archive unavailable. See https://github.com/momics/git-peer#install for the source install.' >&2
    exit 1
}
curl -fsSL "$base/$archive.sha256" -o "$archive.sha256"
if command -v sha256sum >/dev/null; then
    sha256sum -c "$archive.sha256"
else
    shasum -a 256 -c "$archive.sha256"
fi
tar -xzf "$archive"
"./git-peer-$target/install.sh"
