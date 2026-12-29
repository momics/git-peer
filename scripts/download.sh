#!/bin/sh
# Install a GitHub release without a Rust toolchain.
set -eu

usage() {
    printf 'Usage: %s [--verify] [vVERSION]\n' "$0" >&2
    exit 2
}

verify=false
if [ "${1:-}" = --verify ]; then
    verify=true
    shift
fi
[ "$#" -le 1 ] || usage

repo=momics/git-peer
base="https://github.com/$repo/releases"
if [ "$#" -eq 1 ]; then
    version=$1
    case "$version" in
        *[!A-Za-z0-9._+-]*) usage ;;
        v[0-9]*) ;;
        *) usage ;;
    esac
    base="$base/download/$version"
else
    [ "$verify" = false ] || usage
    base="$base/latest/download"
fi

case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) target=aarch64-apple-darwin ;;
    Darwin-x86_64) target=x86_64-apple-darwin ;;
    Linux-aarch64|Linux-arm64) target=aarch64-unknown-linux-gnu ;;
    Linux-x86_64) target=x86_64-unknown-linux-gnu ;;
    *) echo "No archive for this platform. Build from source instead." >&2; exit 1 ;;
esac
command -v git >/dev/null || { echo "Install Git first." >&2; exit 1; }
if [ "$verify" = true ] && ! command -v gh >/dev/null; then
    echo 'Install and authenticate the GitHub CLI to use --verify.' >&2
    exit 1
fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
archive="git-peer-$target.tar.gz"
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
if [ "$verify" = true ]; then
    gh attestation verify "$archive" --repo "$repo" \
        --signer-workflow "$repo/.github/workflows/release.yml" \
        --source-ref "refs/tags/$version"
fi
tar -xzf "$archive"
"./git-peer-$target/install.sh"
