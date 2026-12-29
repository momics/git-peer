#!/bin/sh
set -eu

project=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
binary=${1:-"$project/target/debug/git-peer"}
case "$binary" in
    /*) ;;
    *) binary="$PWD/$binary" ;;
esac
test -x "$binary" || { echo "Build git-peer or pass its executable path." >&2; exit 1; }

# Keep paths short enough for Unix sockets on macOS and Linux.
root=$(mktemp -d /tmp/git-peer.XXXXXX)
alice_pid=
bob_pid=
cleanup() {
    result=$?
    trap - EXIT
    if [ -n "$alice_pid" ]; then kill "$alice_pid" 2>/dev/null || true; wait "$alice_pid" || true; fi
    if [ -n "$bob_pid" ]; then kill "$bob_pid" 2>/dev/null || true; wait "$bob_pid" || true; fi
    if [ "$result" -ne 0 ]; then
        for log in "$root/alice.log" "$root/bob.log" "$root/expected-error"; do
            if [ -f "$log" ]; then cat "$log" >&2; fi
        done
    fi
    rm -rf "$root"
    exit "$result"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir "$root/bin" "$root/network" "$root/home" "$root/untrusted-bin"
ln -s "$binary" "$root/bin/git-peer"
ln -s "$binary" "$root/bin/git-remote-git+iroh"
printf '#!/bin/sh\nexit 97\n' >"$root/untrusted-bin/git"
chmod +x "$root/untrusted-bin/git"
export PATH="$root/bin:$PATH"
export GIT_PEER_TEST_DIR="$root/network"
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
unset GIT_PEER_GIT
export GIT_AUTHOR_NAME=Tester GIT_AUTHOR_EMAIL=tester@example.invalid
export GIT_COMMITTER_NAME=Tester GIT_COMMITTER_EMAIL=tester@example.invalid

alice() {
    XDG_CONFIG_HOME="$root/alice/c" XDG_DATA_HOME="$root/alice/d" "$@"
}
bob() {
    XDG_CONFIG_HOME="$root/bob/c" XDG_DATA_HOME="$root/bob/d" "$@"
}
carol() {
    XDG_CONFIG_HOME="$root/carol/c" XDG_DATA_HOME="$root/carol/d" "$@"
}

wait_for_listener() {
    data="$1"
    pid="$2"
    attempts=0
    while [ ! -S "$data/git-peer/peer.sock" ]; do
        kill -0 "$pid"
        attempts=$((attempts + 1))
        if [ "$attempts" -ge 100 ]; then
            echo "Timed out waiting for $data" >&2
            exit 1
        fi
        sleep 0.1
    done
}

expect_failure() {
    if "$@" >"$root/expected-output" 2>"$root/expected-error"; then
        echo "Unexpected success: $*" >&2
        exit 1
    fi
}

git init -q --initial-branch main "$root/app"
git init -q --initial-branch main "$root/tools"
printf 'initial\n' > "$root/app/file"
git -C "$root/app" add file
git -C "$root/app" commit -qm base
git -C "$root/tools" commit --allow-empty -qm tools
git clone -q "$root/app" "$root/bob-app"
git -C "$root/bob-app" remote remove origin

alice_id=$(alice git peer id)
bob_id=$(bob git peer id)
carol_id=$(carol git peer id)
alice_url=${alice_id%%\?*}
alice git peer repo add "$root/app"
alice git peer repo add "$root/tools"
alice git peer admit "$bob_id" app --as bob --yes
alice git peer add "$carol_id" --as carol --yes
env HOME="$root/home" XDG_CONFIG_HOME="$root/alice/c" XDG_DATA_HOME="$root/alice/d" \
    PATH="$root/untrusted-bin:$PATH" GIT_CONFIG_COUNT=1 \
    GIT_CONFIG_KEY_0=uploadpack.hideRefs GIT_CONFIG_VALUE_0=refs/heads \
    git-peer serve >"$root/alice.log" 2>&1 &
alice_pid=$!
wait_for_listener "$root/alice/d" "$alice_pid"

carol git peer add "$alice_id" --as alice --yes
expect_failure carol git peer repos alice
test ! -s "$root/expected-output"
expect_failure carol git ls-remote "$alice_url/app"

bob git peer add "$alice_id" --as alice --yes
bob git peer repos alice > "$root/available"
grep -qF "$alice_url/app" "$root/available"
if grep -qF "$alice_url/tools" "$root/available"; then exit 1; fi
expect_failure bob git ls-remote "$alice_url/tools"
cp "$root/expected-error" "$root/denied"
expect_failure bob git ls-remote "$alice_url/unknown"
cmp "$root/denied" "$root/expected-error"
bob git clone -q "$alice_url/app" "$root/native-clone"
test "$(git -C "$root/native-clone" rev-parse HEAD)" = "$(git -C "$root/app" rev-parse HEAD)"
pasted_url=$(printf '%s\n\n/app' "$alice_url")
bob git clone -q "$pasted_url" "$root/pasted-clone"
test "$(git -C "$root/pasted-clone" rev-parse HEAD)" = "$(git -C "$root/app" rev-parse HEAD)"

alice git peer admit bob tools
bob git peer repos alice > "$root/available"
grep -qF "$alice_url/app" "$root/available"
grep -qF "$alice_url/tools" "$root/available"
bob git ls-remote "$alice_url/tools" >/dev/null

mv "$root/app" "$root/original-app"
git init -q --initial-branch main "$root/app"
git -C "$root/app" commit --allow-empty -qm replacement
expect_failure bob git ls-remote "$alice_url/app"
cmp "$root/denied" "$root/expected-error"
bob git peer repos alice >"$root/available"
grep -qF "$alice_url/tools" "$root/available"
if grep -qF "$alice_url/app" "$root/available"; then exit 1; fi
mv "$root/app" "$root/replacement-app"
mv "$root/original-app" "$root/app"
bob git ls-remote "$alice_url/app" >/dev/null

printf 'alice\n' > "$root/app/file"
git -C "$root/app" commit -qam alice
git -C "$root/app" tag alice-tag
printf 'bob\n' > "$root/bob-app/file"
git -C "$root/bob-app" commit -qam bob
git -C "$root/bob-app" tag bob-tag
printf 'staged\n' > "$root/bob-app/file"
git -C "$root/bob-app" add file
printf 'dirty\n' > "$root/bob-app/file"
printf 'untracked\n' > "$root/bob-app/untracked"

cd "$root/bob-app"
bob git peer add alice/app
test "$(git config remote.alice.url)" = "$alice_url/app"
test "$(git config remote.alice.fetch)" = "+refs/heads/*:refs/remotes/alice/*"
test "$(git config remote.alice.tagOpt)" = "--no-tags"
git for-each-ref refs/heads refs/tags > "$root/refs"
cp .git/index "$root/index"
cp file "$root/file"
cp untracked "$root/untracked"
env HOME="$root/home" XDG_CONFIG_HOME="$root/bob/c" XDG_DATA_HOME="$root/bob/d" \
    git-peer serve >"$root/bob.log" 2>&1 &
bob_pid=$!
wait_for_listener "$root/bob/d" "$bob_pid"
# The helper can reach Alice only through Bob's running endpoint here.
bob env GIT_PEER_TEST_DIR="$root/unavailable-network" git fetch alice
test "$(git rev-parse refs/remotes/alice/main)" = "$(git -C "$root/app" rev-parse HEAD)"
git for-each-ref refs/heads refs/tags > "$root/actual-refs"
cmp "$root/refs" "$root/actual-refs"
cmp "$root/index" .git/index
cmp "$root/file" file
cmp "$root/untracked" untracked
expect_failure bob git push alice HEAD:refs/heads/refused
if git -C "$root/app" show-ref --verify --quiet refs/heads/refused; then exit 1; fi

alice_config=$(alice git peer config path)
cp "$alice_config" "$root/good-config"
printf '[invalid\n' > "$alice_config"
expect_failure alice git peer status
grep -q '^git peer: configuration error:' "$root/expected-error"
expect_failure bob git peer repos alice
test ! -s "$root/expected-output"
expect_failure bob git ls-remote "$alice_url/app"
mv "$root/good-config" "$alice_config"
alice git peer status | grep -q '^ready .* 2$'
bob git ls-remote "$alice_url/app" >/dev/null

alice git peer revoke bob app
bob git peer repos alice > "$root/available"
grep -qF "$alice_url/tools" "$root/available"
if grep -qF "$alice_url/app" "$root/available"; then exit 1; fi
expect_failure bob git fetch alice
alice git peer revoke bob tools
expect_failure bob git peer repos alice
test ! -s "$root/expected-output"
expect_failure bob git ls-remote "$alice_url/tools"
alice git peer admit bob tools
bob git peer repos alice | grep -qF "$alice_url/tools"
bob git ls-remote "$alice_url/tools" >/dev/null

alice git peer repo remove tools
test -d "$root/tools/.git"
alice git peer repo add "$root/tools"
expect_failure bob git peer repos alice
expect_failure bob git ls-remote "$alice_url/tools"

printf 'git peer smoke test passed\n'
