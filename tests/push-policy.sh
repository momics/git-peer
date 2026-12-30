#!/bin/sh
set -eu

project=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
binary=${1:-"${CARGO_TARGET_DIR:-"$project/target"}/debug/git-peer"}
case "$binary" in /*) ;; *) binary="$PWD/$binary" ;; esac
test -x "$binary"
scratch=$(mktemp -d /tmp/git-peer-policy.XXXXXX)
trap 'rm -rf "$scratch"' EXIT
export HOME="$scratch/home" XDG_CONFIG_HOME="$scratch/config" XDG_DATA_HOME="$scratch/data"
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
mkdir "$HOME"

reject() {
    expected=$1
    shift
    if "$@" > "$scratch/diagnostic" 2>&1; then
        echo 'A conflicting permission or reservation was accepted' >&2
        exit 1
    fi
    grep -Fq "$expected" "$scratch/diagnostic" || { cat "$scratch/diagnostic" >&2; exit 1; }
}

identity() {
    XDG_CONFIG_HOME="$scratch/$1-config" XDG_DATA_HOME="$scratch/$1-data" "$binary" id
}
bob=$(identity bob)
charlie=$(identity charlie)
"$binary" --yes add "$bob" --as bob >/dev/null
"$binary" --yes add "$charlie" --as charlie >/dev/null
app="$scratch/app"
bare="$scratch/bare"
git init -q "$app"
git -C "$app" -c user.email=fixture@example.test -c user.name=Fixture commit --quiet --allow-empty -m initial
git clone -q --bare "$app" "$bare"
"$binary" repo add "$app" >/dev/null
"$binary" repo add "$bare" >/dev/null
policy=$("$binary" config path)
registrations=$(grep '^registration = ' "$policy")
test "$(printf '%s\n' "$registrations" | sort -u | wc -l | tr -d ' ')" = 2

"$binary" admit bob app >/dev/null
reject 'direct writes require a bare repository' "$binary" admit bob app --write
git -C "$app" remote add bob "$bare"
reject 'conflicts with an existing Git remote' "$binary" admit bob app --push
git -C "$app" remote remove bob
git -C "$app" config remote.other.fetch '+refs/heads/*:refs/remotes/*'
reject 'conflicts with an existing Git fetch refspec' "$binary" admit bob app --push
git -C "$app" config --unset remote.other.fetch
git -C "$app" symbolic-ref refs/remotes/bob/HEAD refs/remotes/bob/missing
reject 'existing symbolic Git ref' "$binary" admit bob app --push
git -C "$app" symbolic-ref --delete refs/remotes/bob/HEAD

"$binary" admit bob app --push >/dev/null
"$binary" admit bob app >/dev/null
"$binary" list | grep '^push[[:space:]]app.*refs/remotes/bob/\*' >/dev/null
reject 'requires a single registration' "$binary" repo add "$app" --as alternate
"$binary" --yes add "$bob" --as bob-renamed >/dev/null
"$binary" revoke bob-renamed app >/dev/null

# Remove the old contact label, then reuse it for another key. Neither operation transfers the inbox.
sed '/^bob = /d' "$policy" > "$scratch/updated.toml"
mv "$scratch/updated.toml" "$policy"
"$binary" --yes add "$charlie" --as bob >/dev/null
reject 'reserved for a different key' "$binary" admit bob app --push
"$binary" admit bob-renamed app --push >/dev/null
"$binary" list | grep '^push[[:space:]]app.*refs/remotes/bob/\*' >/dev/null
reject 'conflicts with a reserved inbox' sh -c 'cd "$1" && exec "$2" add bob/app' sh "$app" "$binary"
"$binary" revoke bob-renamed app --push >/dev/null
"$binary" list | grep '^read[[:space:]]app[[:space:]]' >/dev/null
if "$binary" list | grep '^push[[:space:]]app[[:space:]]' >/dev/null; then
    echo 'Push permission survived push-only revoke' >&2
    exit 1
fi

"$binary" admit bob-renamed bare --push >/dev/null
reject 'requires confirmation' "$binary" admit bob-renamed bare --write
"$binary" admit bob-renamed bare --write --yes >/dev/null
"$binary" list | grep '^write[[:space:]]bare.*bare repository' >/dev/null
git --git-dir "$bare" worktree add --quiet --detach "$scratch/linked"
reject 'without attached worktrees' "$binary" admit charlie bare --write

test "$(grep '^registration = ' "$policy")" = "$registrations"
printf '%s\n' 'Push policy smoke test passed'
