#!/bin/sh
# Install a GitHub release without a Rust toolchain.
set -eu

usage() {
    printf 'Usage: %s [--verify] [vVERSION]\n' "$0" >&2
    exit 2
}

verify=false
stage=
if [ "${1:-}" = --stage ]; then
    [ "$#" -ge 3 ] || usage
    stage=$2
    case "$stage" in /*) ;; *) usage ;; esac
    shift 2
fi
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
    [ "$verify" = false ] && [ -z "$stage" ] || usage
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
curl -q --proto '=https' --proto-redir '=https' --connect-timeout 15 --max-time 180 \
    -fsSL "$base/$archive" -o "$archive" || {
    echo 'Archive unavailable. See https://github.com/momics/git-peer#install for the source install.' >&2
    exit 1
}
curl -q --proto '=https' --proto-redir '=https' --connect-timeout 15 --max-time 60 \
    -fsSL "$base/$archive.sha256" -o "$archive.sha256"
if command -v sha256sum >/dev/null; then
    checksum=$(sha256sum "$archive")
else
    checksum=$(shasum -a 256 "$archive")
fi
if [ "$checksum" != "$(cat "$archive.sha256")" ]; then
    echo 'Release archive checksum verification failed.' >&2
    exit 1
fi
if [ "$verify" = true ]; then
    gh attestation verify "$archive" --repo "$repo" \
        --signer-workflow "$repo/.github/workflows/release.yml" \
        --source-ref "refs/tags/$version"
fi
if [ -n "$stage" ]; then
    tar -xOzf "$archive" "git-peer-$target/git-peer" > "$stage"
else
    tar -xzf "$archive"
    "./git-peer-$target/install.sh"
fi
