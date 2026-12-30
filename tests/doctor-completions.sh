#!/bin/sh
set -eu

project=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
binary=${1:-"${CARGO_TARGET_DIR:-"$project/target"}/debug/git-peer"}
case "$binary" in /*) ;; *) binary="$PWD/$binary" ;; esac
test -x "$binary"

root=$(mktemp -d /tmp/gp-doctor.XXXXXX)
trap 'rm -rf "$root"' EXIT
export HOME="$root/home" XDG_CONFIG_HOME="$root/config" XDG_DATA_HOME="$root/data"
export PATH="$root/bin:$PATH" GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
mkdir "$HOME" "$root/bin"
ln -s "$binary" "$root/bin/git-peer"
ln -s "$binary" "$root/bin/git-remote-git+iroh"

git peer doctor > "$root/doctor"
grep -q 'No identity exists yet' "$root/doctor"
grep -q 'Git remote helper found' "$root/doctor"
test ! -e "$XDG_DATA_HOME"
test ! -e "$XDG_CONFIG_HOME"
git peer --json status > "$root/empty.json"
test ! -e "$XDG_DATA_HOME"
test ! -e "$XDG_CONFIG_HOME"

git init -q --initial-branch main "$root/project"
git peer repo add "$root/project"
identity=$(git peer id)
git peer --json status > "$root/configured.json"
python3 - "$root" "${identity#git+iroh://}" <<'PY'
import json
from pathlib import Path
import sys

root = Path(sys.argv[1])
empty = json.loads((root / "empty.json").read_text())
configured = json.loads((root / "configured.json").read_text())
assert empty.keys() == {"state", "ready", "managed", "autostart", "identity",
                        "public_key", "repositories", "peers"}
assert empty["public_key"] is None and empty["repositories"] == []
assert not empty["ready"] and not configured["ready"]
assert configured["public_key"] == sys.argv[2]
assert configured["repositories"] == [{"name": "project", "readers": 0, "state": "available"}]
PY

git peer completions bash > "$root/bash"
bash -n "$root/bash"
bash -c 'source "$1"; __gitcomp(){ printf "%s\n" "$1"; }; words=(git peer repo ""); cword=3; _git_peer' bash "$root/bash" | grep -qw pin
git peer completions zsh > "$root/zsh"
if command -v zsh >/dev/null; then
    zsh -n "$root/zsh"
    zsh -fc 'compdef(){ :; }; source "$1"; compadd(){ printf "%s\n" "$@"; }; words=(peer repo ""); CURRENT=3; _git-peer' zsh "$root/zsh" | grep -qw pin
fi
git peer completions fish > "$root/fish"
grep -q "__git_peer_context '/repo'.* -a 'pin'" "$root/fish"
if command -v fish >/dev/null; then
    fish -n "$root/fish"
fi
printf '%s\n' 'Doctor, JSON status and completions smoke test passed'
