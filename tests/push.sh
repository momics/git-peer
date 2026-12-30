#!/bin/sh
set -eu

project=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
binary=${1:-"${CARGO_TARGET_DIR:-"$project/target"}/debug/git-peer"}
case "$binary" in /*) ;; *) binary="$PWD/$binary" ;; esac
test -x "$binary"

root=$(mktemp -d /tmp/gp-push.XXXXXX)
alice_pid=
bob_pid=
client_pid=
stage=setup
cleanup() {
    result=$?
    trap - EXIT
    for pid in "$client_pid" "$bob_pid" "$alice_pid"; do
        if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || true; wait "$pid" || true; fi
    done
    if [ "$result" -ne 0 ]; then
        printf 'Push smoke test failed during %s.\n' "$stage" >&2
        for log in alice.log bob.log denied-output rejection paused-push batch-output; do
            if [ -f "$root/$log" ]; then cat "$root/$log" >&2; fi
        done
    fi
    rm -rf "$root"
    exit "$result"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir "$root/bin" "$root/network" "$root/home"
ln -s "$binary" "$root/bin/git-peer"
ln -s "$binary" "$root/bin/git-remote-git+iroh"
export PATH="$root/bin:$PATH" HOME="$root/home" GIT_PEER_TEST_DIR="$root/network"
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME=Tester GIT_AUTHOR_EMAIL=tester@example.invalid
export GIT_COMMITTER_NAME=Tester GIT_COMMITTER_EMAIL=tester@example.invalid
unset GIT_PEER_GIT

alice() { XDG_CONFIG_HOME="$root/a/c" XDG_DATA_HOME="$root/a/d" "$@"; }
bob() { XDG_CONFIG_HOME="$root/b/c" XDG_DATA_HOME="$root/b/d" "$@"; }
carol() { XDG_CONFIG_HOME="$root/c/c" XDG_DATA_HOME="$root/c/d" "$@"; }
unknown() { XDG_CONFIG_HOME="$root/u/c" XDG_DATA_HOME="$root/u/d" "$@"; }

wait_for_listener() {
    attempts=0
    while [ ! -S "$1/git-peer/peer.sock" ]; do
        kill -0 "$2"
        attempts=$((attempts + 1))
        test "$attempts" -le 100
        sleep 0.1
    done
}

reject() {
    if "$@" >"$root/denied-output" 2>"$root/rejection"; then
        echo 'Expected Git operation to fail.' >&2
        exit 1
    fi
}

assert_ref() {
    test "$(git -C "$1" rev-parse --verify "$2")" = "$3"
}

assert_no_ref() {
    if git -C "$1" show-ref --verify --quiet "$2"; then
        printf 'Unexpected ref %s in %s\n' "$2" "$1" >&2
        exit 1
    fi
}

git init --quiet --initial-branch main "$root/project"
printf 'base\n' >"$root/project/document"
git -C "$root/project" add document
git -C "$root/project" commit -qm base
base=$(git -C "$root/project" rev-parse HEAD)
git clone -q --bare "$root/project" "$root/server.git"
git -C "$root/project" commit --allow-empty -qm host
host=$(git -C "$root/project" rev-parse HEAD)
printf 'local work\n' >"$root/project/document"
git -C "$root/project" add document
printf 'dirty worktree\n' >"$root/project/document"
cp "$root/project/.git/index" "$root/host-index"
cp "$root/project/document" "$root/host-document"

alice_id=$(alice git peer id)
alice_url=${alice_id%%\?*}
bob_id=$(bob git peer id)
carol_id=$(carol git peer id)
alice git peer repo add "$root/project" --as project
alice git peer repo add "$root/server.git" --as server
alice git peer admit "$bob_id" project --as bob --yes
alice git peer admit "$bob_id" server --as bob --write --yes
alice git peer admit "$carol_id" project --as carol --yes

env XDG_CONFIG_HOME="$root/a/c" XDG_DATA_HOME="$root/a/d" git-peer serve >"$root/alice.log" 2>&1 &
alice_pid=$!
wait_for_listener "$root/a/d" "$alice_pid"
unknown_id=$(unknown git peer id)
for attempt in 1 2 3; do
    reject unknown git ls-remote "$alice_url/project?inbox=1"
done

stage='unavailable registered repository at handshake'
mv "$root/project/.git" "$root/disabled-git-dir"
reject carol git ls-remote "$alice_url/project"
kill "$alice_pid"
wait "$alice_pid"
alice_pid=
alice git peer activity --json >"$root/unavailable.jsonl"
alice git peer activity --denied --json >"$root/denied-connections.jsonl"
mv "$root/disabled-git-dir" "$root/project/.git"
env XDG_CONFIG_HOME="$root/a/c" XDG_DATA_HOME="$root/a/d" git-peer serve >>"$root/alice.log" 2>&1 &
alice_pid=$!
wait_for_listener "$root/a/d" "$alice_pid"

stage='first inbox push from a clone'
bob git clone -q --origin alice "$alice_url/project" "$root/client"
cd "$root/client"
bob git fetch alice
test "$(git rev-parse refs/remotes/alice/main)" = "$host"
git reset -q --hard "$base"
git commit --allow-empty -qm submission
submission=$(git rev-parse HEAD)
reject bob git push alice main
test ! -s "$root/denied-output"
if git config --local --get remote.alice.git-peer-push; then exit 1; fi
assert_no_ref "$root/project" refs/remotes/bob/main
alice git peer admit bob project --push --yes
bob git push alice main
inbox_pin=$(git config --local --get remote.alice.git-peer-push)
bob git peer add "$alice_id" --as alice --yes >/dev/null
bob git peer doctor alice | grep -q '^alice responded\.'
test "$(git -C "$root/project" rev-parse refs/remotes/bob/main)" = "$submission"
bob git push alice main
bob git push --dry-run alice HEAD:refs/heads/dry-run
assert_no_ref "$root/project" refs/remotes/bob/dry-run
test "$(git -C "$root/project" rev-parse refs/heads/main)" = "$host"
test "$(git rev-parse refs/remotes/alice/main)" = "$host"
cmp "$root/host-index" "$root/project/.git/index"
cmp "$root/host-document" "$root/project/document"

bob git ls-remote alice >"$root/normal-refs"
if grep -q 'refs/remotes/bob/' "$root/normal-refs"; then exit 1; fi
reject carol git ls-remote "$alice_url/project?inbox=1"
alice git peer admit carol project --push --yes
carol git push alice HEAD:refs/heads/review
carol git ls-remote "$alice_url/project?inbox=1" >"$root/carol-inbox"
grep -q 'refs/remotes/carol/review$' "$root/carol-inbox"
if grep -q 'refs/remotes/bob/' "$root/carol-inbox"; then exit 1; fi
bob env GIT_TRACE_PACKET=1 git ls-remote "$alice_url/project?inbox=1" >"$root/inbox-refs" 2>"$root/inbox-packets"
grep -q 'refs/remotes/bob/main$' "$root/inbox-refs"
if grep -Eq 'refs/heads/|refs/remotes/carol/|HEAD$' "$root/inbox-refs"; then exit 1; fi
if grep -q 'symref=HEAD:' "$root/inbox-packets"; then exit 1; fi
bob git fetch "$alice_url/project?inbox=1" refs/remotes/bob/main
test "$(git rev-parse FETCH_HEAD)" = "$submission"
test "$(git remote)" = alice

git checkout -qb explicit-upstream
bob git push -u alice explicit-upstream
test "$(git config branch.explicit-upstream.remote)" = alice
test "$(git config branch.explicit-upstream.merge)" = refs/heads/explicit-upstream
test "$(git -C "$root/project" rev-parse refs/remotes/bob/explicit-upstream)" = "$submission"
if git show-ref --verify --quiet refs/remotes/alice/explicit-upstream; then exit 1; fi
git checkout -qb automatic-upstream
bob git -c push.autoSetupRemote=true -c push.default=current push alice
test "$(git config branch.automatic-upstream.remote)" = alice
test "$(git config branch.automatic-upstream.merge)" = refs/heads/automatic-upstream
test "$(git -C "$root/project" rev-parse refs/remotes/bob/automatic-upstream)" = "$submission"
if git show-ref --verify --quiet refs/remotes/alice/automatic-upstream; then exit 1; fi
git checkout -q main

env XDG_CONFIG_HOME="$root/b/c" XDG_DATA_HOME="$root/b/d" git-peer serve >"$root/bob.log" 2>&1 &
bob_pid=$!
wait_for_listener "$root/b/d" "$bob_pid"
stage='inbox rules and destination pin'
git commit --allow-empty -qm update
update=$(git rev-parse HEAD)
bob env GIT_PEER_TEST_DIR="$root/missing-network" git push alice main
test "$(git -C "$root/project" rev-parse refs/remotes/bob/main)" = "$update"
reject bob git push --force alice "$base:refs/heads/main"
reject bob git push alice :refs/heads/main
reject bob git push alice HEAD:refs/tags/rejected
git branch another
reject bob git push alice main another
test "$(git -C "$root/project" rev-parse refs/remotes/bob/main)" = "$update"
git config --add remote.alice.pushurl "$alice_url/project"
git config --add remote.alice.pushurl "$alice_url/server"
reject bob git push alice main
grep -q 'exactly one push URL' "$root/rejection"
test "$(git -C "$root/project" rev-parse refs/remotes/bob/main)" = "$update"
git config --unset-all remote.alice.pushurl
git remote set-url --push alice "$alice_url/server"
reject bob git push alice main
grep -q 'push URL changed' "$root/rejection"
carol_url=${carol_id%%\?*}
git remote set-url --push alice "$carol_url/project"
reject bob git push alice main
grep -q 'push URL changed' "$root/rejection"
test "$(git config --local --get remote.alice.git-peer-push)" = "$inbox_pin"
git remote set-url --push alice "$alice_url/project"
alice git peer admit bob project --read --yes
reject bob git ls-remote "$alice_url/project?inbox=1"
bob git ls-remote alice >"$root/normal-refs"
if grep -q 'refs/remotes/bob/' "$root/normal-refs"; then exit 1; fi
alice git peer revoke bob project
reject bob git push alice main
reject bob git ls-remote "$alice_url/project?inbox=1"

stage='first direct push from a clone'
bob git clone -q --origin home "$alice_url/server" "$root/direct"
cd "$root/direct"
server="$root/server.git"
git commit --allow-empty -qm direct
direct=$(git rev-parse HEAD)
bob git push home
direct_pin=$(git config --local --get remote.home.git-peer-push)
assert_ref "$server" refs/heads/main "$direct"
assert_ref "$root/direct" refs/remotes/home/main "$direct"
test "$(git rev-parse main@{upstream})" = "$direct"

stage='native bare refs and Git configuration'
git branch review
git branch review-extra
git tag -am release release
release=$(git rev-parse refs/tags/release)
bob git push home review review-extra refs/tags/release
assert_ref "$server" refs/heads/review "$direct"
assert_ref "$server" refs/heads/review-extra "$direct"
assert_ref "$server" refs/tags/release "$release"

git -C "$server" config receive.denyNonFastForwards true
reject bob git push --force home "$base:refs/heads/review"
grep -qi 'non-fast-forward' "$root/rejection"
assert_ref "$server" refs/heads/review "$direct"
git -C "$server" config receive.denyNonFastForwards false
bob git push --force home "$base:refs/heads/review"
assert_ref "$server" refs/heads/review "$base"

git -C "$server" config receive.denyDeletes true
reject bob git push home :refs/heads/review
grep -qi 'deletion prohibited' "$root/rejection"
assert_ref "$server" refs/heads/review "$base"
git -C "$server" config receive.denyDeletes false
bob git push home :refs/heads/review :refs/tags/release
assert_no_ref "$server" refs/heads/review
assert_no_ref "$server" refs/tags/release

git -C "$server" config receive.hideRefs refs/heads/protected
reject bob git push home HEAD:refs/heads/protected
grep -qi 'hidden ref' "$root/rejection"
assert_no_ref "$server" refs/heads/protected
git -C "$server" config --unset receive.hideRefs

stage='protect remote-tracking refs from symbolic aliases'
git -C "$server" update-ref refs/remotes/fixture/reserved "$base"
git -C "$server" symbolic-ref refs/heads/reserved-alias refs/remotes/fixture/reserved
reject bob git push home HEAD:refs/remotes/fixture/reserved
reject bob git push home HEAD:refs/heads/reserved-alias
assert_ref "$server" refs/remotes/fixture/reserved "$base"
test "$(git -C "$server" symbolic-ref refs/heads/reserved-alias)" = refs/remotes/fixture/reserved
git -C "$server" symbolic-ref --delete refs/heads/reserved-alias
git -C "$server" update-ref -d refs/remotes/fixture/reserved "$base"

stage='custom proc-receive routing'
git -C "$server" config receive.procReceiveRefs refs/heads/managed/
cat >"$server/hooks/proc-receive" <<'HOOK'
#!/bin/sh
touch fixture.proc-receive-ran
exit 1
HOOK
chmod +x "$server/hooks/proc-receive"
reject bob git push home HEAD:refs/heads/managed/blocked
grep -q 'proc-receive' "$root/rejection"
assert_no_ref "$server" refs/heads/managed/blocked
test ! -e "$server/fixture.proc-receive-ran"
bob git push home HEAD:refs/heads/ordinary
assert_ref "$server" refs/heads/ordinary "$direct"
test ! -e "$server/fixture.proc-receive-ran"
git -C "$server" config --unset receive.procReceiveRefs

stage='large native ref batch'
set --
tag=1
while [ "$tag" -le 80 ]; do
    git tag "batch-$tag"
    set -- "$@" "refs/tags/batch-$tag"
    tag=$((tag + 1))
done
bob git push home "$@" >"$root/batch-output" 2>&1
for reference do
    assert_ref "$server" "$reference" "$direct"
done
rm "$root/batch-output"

stage='native bare hooks, partial success and atomic rejection'
git -C "$server" config core.hooksPath test-hooks
mkdir "$server/test-hooks"
cat >"$server/test-hooks/pre-receive" <<'HOOK'
#!/bin/sh
cat >>fixture.pre-receive
if [ -f fixture.reject-all ]; then
    echo 'fixture pre-receive rejected the push' >&2
    exit 1
fi
if [ -f fixture.pause ]; then
    touch fixture.paused
    attempts=0
    while [ ! -f fixture.resume ]; do
        attempts=$((attempts + 1))
        test "$attempts" -le 100 || exit 1
        sleep 0.1
    done
fi
HOOK
cat >"$server/test-hooks/update" <<'HOOK'
#!/bin/sh
printf '%s %s %s\n' "$1" "$2" "$3" >>fixture.update
if [ "$1" = refs/heads/hook-blocked ]; then
    echo 'fixture update rejected this ref' >&2
    exit 1
fi
HOOK
cat >"$server/test-hooks/post-receive" <<'HOOK'
#!/bin/sh
cat >>fixture.post-receive
HOOK
chmod +x "$server/test-hooks/"*

touch "$server/fixture.reject-all"
reject bob git push home HEAD:refs/heads/pre-blocked
grep -q 'fixture pre-receive rejected the push' "$root/rejection"
grep -q 'refs/heads/pre-blocked$' "$server/fixture.pre-receive"
assert_no_ref "$server" refs/heads/pre-blocked
test ! -e "$server/fixture.update"
test ! -e "$server/fixture.post-receive"
rm "$server/fixture.reject-all"

reject bob git push home HEAD:refs/heads/accepted HEAD:refs/heads/hook-blocked
grep -q 'fixture update rejected this ref' "$root/rejection"
assert_ref "$server" refs/heads/accepted "$direct"
assert_no_ref "$server" refs/heads/hook-blocked
grep -q 'refs/heads/hook-blocked$' "$server/fixture.pre-receive"
grep -q '^refs/heads/hook-blocked ' "$server/fixture.update"
grep -q 'refs/heads/accepted$' "$server/fixture.post-receive"

reject bob git push --atomic home HEAD:refs/heads/atomic HEAD:refs/heads/hook-blocked
grep -q 'fixture update rejected this ref' "$root/rejection"
assert_no_ref "$server" refs/heads/atomic
assert_no_ref "$server" refs/heads/hook-blocked
test "$(wc -l <"$server/fixture.post-receive" | tr -d ' ')" = 1

stage='concurrent push and live grant recheck'
touch "$server/fixture.pause"
env XDG_CONFIG_HOME="$root/b/c" XDG_DATA_HOME="$root/b/d" \
    git push home HEAD:refs/heads/revoked >"$root/paused-push" 2>&1 &
client_pid=$!
attempts=0
while [ ! -f "$server/fixture.paused" ]; do
    kill -0 "$client_pid"
    attempts=$((attempts + 1))
    test "$attempts" -le 100
    sleep 0.1
done
reject bob git push home HEAD:refs/heads/concurrent
assert_no_ref "$server" refs/heads/concurrent
alice git peer revoke bob server
touch "$server/fixture.resume"
if wait "$client_pid"; then
    client_pid=
    echo 'The paused push succeeded after the grant was revoked.' >&2
    exit 1
fi
client_pid=
assert_no_ref "$server" refs/heads/revoked
rm "$server/fixture.pause"
alice git peer admit bob server --write --yes

stage='direct push safety and confirmed mode transition'
git -C "$server" worktree add --quiet --detach "$root/worktree"
reject bob git push home HEAD:refs/heads/with-worktree
assert_no_ref "$server" refs/heads/with-worktree
git -C "$server" worktree remove "$root/worktree"

alice git peer admit bob server --push --yes
reject bob git push home main
grep -q 'different push destination' "$root/rejection"
test "$(git config --local --get remote.home.git-peer-push)" = "$direct_pin"
assert_no_ref "$server" refs/remotes/bob/main
reject bob git peer push-mode home --push
bob git peer push-mode home --push --yes
bob git push home main
assert_ref "$server" refs/remotes/bob/main "$direct"
assert_ref "$server" refs/heads/main "$direct"
assert_ref "$root/direct" refs/remotes/home/main "$direct"
test "$(wc -l <"$server/fixture.post-receive" | tr -d ' ')" = 1
new_inbox_pin=$(git config --local --get remote.home.git-peer-push)
alice git peer admit bob server --write --yes
reject bob git push home HEAD:refs/heads/unconfirmed-direct
grep -q 'different push destination' "$root/rejection"
test "$(git config --local --get remote.home.git-peer-push)" = "$new_inbox_pin"
assert_no_ref "$server" refs/heads/unconfirmed-direct
assert_no_ref "$server" refs/remotes/bob/unconfirmed-direct

stage='preserved inbox, recent connections and confirmed receipts'
cd "$root/client"
alice git peer repo remove project
alice git peer repo add "$root/project" --as project
alice git peer admit bob project --read
test "$(git -C "$root/project" rev-parse refs/remotes/bob/main)" = "$update"
bob git ls-remote alice >"$root/normal-refs"
if grep -q 'refs/remotes/bob/' "$root/normal-refs"; then exit 1; fi

kill "$alice_pid"
wait "$alice_pid"
alice_pid=
unknown_key=${unknown_id#git+iroh://}
unknown_key=${unknown_key%%\?*}
bob_key=${bob_id#git+iroh://}
bob_key=${bob_key%%\?*}
carol_key=${carol_id#git+iroh://}
carol_key=${carol_key%%\?*}
alice git peer activity --json >"$root/connections.jsonl"
alice git peer activity --push --json >"$root/receipts.jsonl"
bob git peer activity --json >"$root/bob-connections.jsonl"
test ! -s "$root/bob-connections.jsonl"
python3 - "$root" "$unknown_key" "$bob_key" "$carol_key" "$base" "$direct" "$release" <<'PY'
import json
from pathlib import Path
import sys

root = Path(sys.argv[1])
unknown_key, bob_key, carol_key, base, direct, release = sys.argv[2:]
zero = "0" * len(base)

def records(name):
    return [json.loads(line) for line in (root / f"{name}.jsonl").read_text().splitlines()]

events = records("connections")
assert len(events) == 3, events
connections = {event["peer"]: event for event in events}
assert len({event["id"] for event in events}) == 3
assert all(set(event) == {"id", "time", "peer", "status", "count"} for event in events)
assert connections[unknown_key]["count"] == 3
assert connections[unknown_key]["status"] == "denied"
assert connections[bob_key]["status"] == "admitted"
assert connections[carol_key]["status"] == "admitted"
unavailable = {event["peer"]: event for event in records("unavailable")}
assert unavailable[carol_key]["status"] == "unavailable"
assert unavailable[carol_key]["count"] == 1
assert unavailable[unknown_key]["id"] == connections[unknown_key]["id"]
assert records("denied-connections") == [unavailable[unknown_key]]

receipts = records("receipts")
confirmed = {receipt["operation"] for receipt in receipts}
assert len(confirmed) == len(receipts) and len(confirmed) >= 5
assert confirmed.isdisjoint(event["id"] for event in events)
assert any(receipt["peer"] == bob_key and receipt["repository"] == "project"
           and receipt["mode"] == {"Inbox": {"prefix": "bob"}}
           and any(update["reference"] == "refs/remotes/bob/main" for update in receipt["updates"])
           for receipt in receipts)
direct_pushes = [receipt for receipt in receipts if receipt["mode"] == "Direct"]
assert all(receipt["peer"] == bob_key and receipt["repository"] == "server"
           for receipt in direct_pushes)

def ref_updates(receipt):
    return {(update["reference"], update["old"], update["new"])
            for update in receipt["updates"]}

direct_updates = [ref_updates(receipt) for receipt in direct_pushes]
assert {("refs/heads/main", base, direct)} in direct_updates
assert {("refs/heads/review", zero, direct), ("refs/heads/review-extra", zero, direct),
        ("refs/tags/release", zero, release)} in direct_updates
assert {("refs/heads/review", direct, base)} in direct_updates
assert {("refs/heads/review", base, zero), ("refs/tags/release", release, zero)} in direct_updates
assert {("refs/heads/ordinary", zero, direct)} in direct_updates
assert {("refs/heads/accepted", zero, direct)} in direct_updates
assert len(direct_updates) == 7, direct_updates

batch, = [receipt for receipt in direct_pushes if any(
    update["reference"].startswith("refs/tags/batch-") for update in receipt["updates"])]
batch_updates = ref_updates(batch)
assert batch_updates <= {(f"refs/tags/batch-{tag}", zero, direct) for tag in range(1, 81)}
assert len(batch_updates) + batch.get("omitted_updates", 0) == 80, batch

assert all("path" not in receipt and "git_dir" not in receipt for receipt in receipts)
PY
printf '%s\n' 'Native peer push and activity smoke test passed'
