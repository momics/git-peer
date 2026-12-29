#!/bin/sh
set -eu

project=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
binary=${1:-"$project/target/debug/git-peer"}
case "$binary" in
    /*) ;;
    *) binary="$PWD/$binary" ;;
esac
test -x "$binary"

test_dir=$(mktemp -d "${TMPDIR:-/tmp}/git-peer-cli.XXXXXX")
trap 'rm -rf "$test_dir"' EXIT
export XDG_CONFIG_HOME="$test_dir/config"
export XDG_DATA_HOME="$test_dir/data"
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_CONFIG_NOSYSTEM=1
export PATH="$test_dir/bin:$PATH"
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE

mkdir "$test_dir/bin"
ln -s "$binary" "$test_dir/bin/git-peer"
ln -s git-peer "$test_dir/bin/git-remote-git+iroh"
git init -q "$test_dir/server"
git init -q "$test_dir/client"
git init -q --bare "$test_dir/bare"

git peer repo add "$test_dir/server" --as app
git peer repo add "$test_dir/bare" --as tools
identity=$(git peer id)
test "$(git peer id)" = "$identity"
private_dir="$XDG_DATA_HOME/git-peer"
secret="$private_dir/identity.key"
test "$(ls -ld "$private_dir" | cut -c1-10)" = drwx------
test "$(ls -ld "$secret" | cut -c1-10)" = -rw-------

bob=$(XDG_CONFIG_HOME="$test_dir/bob-config" XDG_DATA_HOME="$test_dir/bob-data" git peer id)
git peer admit --yes "$bob?name=bob" app
git peer list | grep '^read[[:space:]]app[[:space:]]' >/dev/null
git peer revoke bob app
if git peer list | grep '^read[[:space:]]app[[:space:]]' >/dev/null; then
    echo "The revoked grant remained in the configuration" >&2
    exit 1
fi
git peer admit bob app
git peer repo remove app
git peer repo add "$test_dir/server" --as app
test "$(git peer list | wc -l | tr -d ' ')" = 1

git -C "$test_dir/client" peer add --yes "$identity/app?name=alice"
git -C "$test_dir/client" peer add alice/app
test "$(git -C "$test_dir/client" config --get remote.alice.url)" = "$identity/app"
test "$(git -C "$test_dir/client" config --get remote.alice.fetch)" = '+refs/heads/*:refs/remotes/alice/*'
test "$(git -C "$test_dir/client" config --get remote.alice.tagOpt)" = '--no-tags'
if git -C "$test_dir/client" peer add --yes --as alice "$bob/app"; then
    echo "A different key replaced the saved peer alias" >&2
    exit 1
fi
test "$(printf 'capabilities\n' | git-remote-git+iroh alice "$identity/app")" = connect

test "$(git peer config path)" = "$XDG_CONFIG_HOME/git-peer/config.toml"
if env -u HOME -u XDG_CONFIG_HOME git peer config path > "$test_dir/error" 2>&1; then
    echo "Config path resolved without an absolute XDG or home directory" >&2
    exit 1
fi
grep -q '^git peer: HOME must be an absolute path' "$test_dir/error"
if git peer repo add "$test_dir/server/.git/objects"; then
    echo "A subdirectory was registered as a Git repository" >&2
    exit 1
fi
editor="$test_dir/bin/test editor"
cat > "$editor" <<'EDITOR'
#!/bin/sh
test "$1" = "$XDG_CONFIG_HOME/git-peer/config.toml"
EDITOR
chmod +x "$editor"
EDITOR="'$editor'" git peer config edit

before=$(cksum < "$secret")
chmod 644 "$secret"
if git peer id; then
    echo "Git Peer accepted an identity file with broad permissions" >&2
    exit 1
fi
test "$(cksum < "$secret")" = "$before"
chmod 600 "$secret"

printf '%s\n' 'CLI smoke test passed'

git -C "$test_dir/server" -c user.email=alice@example.test -c user.name=Alice \
    commit --quiet --allow-empty -m initial
git -C "$test_dir/server" worktree add --quiet --detach "$test_dir/linked"
git peer repo add "$test_dir/linked"
git peer repo list | grep "^linked[[:space:]].*$identity/linked" >/dev/null

policy="$XDG_CONFIG_HOME/git-peer/config.toml"
chmod g+w "$policy"
if git peer list; then
    echo "Git Peer accepted a group-writable policy" >&2
    exit 1
fi
chmod g-w "$policy"
mv "$policy" "$policy.saved"
ln -s "$policy.saved" "$policy"
if git peer list; then
    echo "Git Peer followed a policy symlink" >&2
    exit 1
fi
rm "$policy"
mv "$policy.saved" "$policy"

mv "$test_dir/server" "$test_dir/old-server"
git init -q "$test_dir/server"
git peer repo list | grep '^app[[:space:]].*unavailable' >/dev/null
git peer repo list | grep '^linked[[:space:]].*unavailable' >/dev/null

if git peer repo pin app; then
    echo "Git Peer accepted a replacement through the legacy migration command" >&2
    exit 1
fi

cat >> "$policy" <<CONFIG
[repos.legacy]
path = "$test_dir/old-server"
read = ["${bob#git+iroh://}"]
CONFIG
git peer repo list | grep '^legacy[[:space:]].*unpinned' >/dev/null
git peer repo pin legacy
git peer repo list | grep "^legacy[[:space:]].*$identity/legacy" >/dev/null
git peer list | grep '^read[[:space:]]legacy[[:space:]]' >/dev/null
printf '%s\n' 'Policy and repository pin checks passed'
