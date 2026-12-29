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
install -m 644 "$script_dir/../LICENSE" "$bundle/LICENSE"
ln -s git-peer "$bundle/git-remote-git+iroh"
staged_archive="$stage/$archive.tar.gz"
case "$(tar --version)" in
    *bsdtar*)
        COPYFILE_DISABLE=1 tar --format=ustar --uid 0 --gid 0 --uname '' --gname '' \
            --no-xattrs --no-acls --no-fflags --no-mac-metadata \
            -C "$stage" -czf "$staged_archive" "$archive"
        ;;
    *"GNU tar"*)
        tar --format=ustar --owner=0 --group=0 --numeric-owner \
            --no-xattrs --no-acls --no-selinux \
            -C "$stage" -czf "$staged_archive" "$archive"
        ;;
    *) printf '%s\n' 'Packaging requires GNU tar or bsdtar.' >&2; exit 1 ;;
esac
python3 "$script_dir/check-archive.py" "$staged_archive"
mv -f "$staged_archive" "$output_dir/$archive.tar.gz"
printf '%s\n' "$output_dir/$archive.tar.gz"
(
    cd "$output_dir"
    if command -v sha256sum >/dev/null; then
        sha256sum "$archive.tar.gz"
    else
        shasum -a 256 "$archive.tar.gz"
    fi > "$archive.tar.gz.sha256"
)
