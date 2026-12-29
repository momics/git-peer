#!/bin/sh
set -eu

if [ "$#" -ne 3 ]; then
    printf 'Usage: %s <release-binary> <rust-target> <output-directory>\n' "$0" >&2
    exit 2
fi
binary=$1
target=$2
output_dir=$3
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
case "$target" in
    *[!a-zA-Z0-9._-]* | '') printf 'Invalid target %s\n' "$target" >&2; exit 2 ;;
esac
mkdir -p "$output_dir"
output_dir=$(CDPATH= cd -- "$output_dir" && pwd)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
archive="git-peer-$target"
bundle="$stage/$archive"
mkdir "$bundle"
install -m 755 "$binary" "$bundle/git-peer"
install -m 755 "$script_dir/install.sh" "$bundle/install.sh"
ln -s git-peer "$bundle/git-remote-git+iroh"
tar -C "$stage" -czf "$output_dir/$archive.tar.gz" "$archive"
printf '%s\n' "$output_dir/$archive.tar.gz"
