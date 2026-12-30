#!/bin/sh
set -eu

project=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
binary=${1:-"$project/target/debug/git-peer"}
scratch=$(mktemp -d /tmp/git-peer-upgrade.XXXXXX)
old_pid=
new_pid=
cleanup() {
    for pid in "$new_pid" "$old_pid"; do
        if [ -n "$pid" ]; then
            kill "$pid" 2>/dev/null || :
            wait "$pid" 2>/dev/null || :
        fi
    done
    rm -rf "$scratch"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
export HOME="$scratch/home"
export XDG_CONFIG_HOME="$scratch/config" XDG_DATA_HOME="$scratch/data"
export XDG_RUNTIME_DIR="$scratch/runtime"
export GIT_PEER_BIN_DIR="$scratch/bin"
export PATH="$scratch/mock:$GIT_PEER_BIN_DIR:$PATH"
mkdir -p "$HOME" "$scratch/mock" "$XDG_RUNTIME_DIR"
sh "$project/scripts/install.sh" "$binary" >/dev/null

export FIXTURE="$scratch"
export INSTALLED="$GIT_PEER_BIN_DIR/git-peer"
export NEXT_VERSION=99.0.0
cp "$INSTALLED" "$scratch/original"
has_ui=0
if git peer ui --help >/dev/null 2>&1; then
    has_ui=1
fi
current=$(git peer --version)
current=${current##* }
identity=$(git peer id)
secret="$XDG_DATA_HOME/git-peer/identity.key"
cp "$secret" "$scratch/identity.key"
git init -q --bare "$scratch/sample"
git peer repo add "$scratch/sample" >/dev/null
policy=$(git peer config path)
cp "$policy" "$scratch/config.toml"

case "$(uname -s):$(uname -m)" in
    Darwin:arm64) target=aarch64-apple-darwin ;;
    Darwin:x86_64) target=x86_64-apple-darwin ;;
    Linux:aarch64|Linux:arm64) target=aarch64-unknown-linux-gnu ;;
    Linux:x86_64) target=x86_64-unknown-linux-gnu ;;
    *) echo "Unsupported release target for test" >&2; exit 1 ;;
esac
export ASSET="git-peer-$target.tar.gz"
export RELEASE_TAG="v$current"

cat > "$scratch/mock/curl" <<'MOCK'
#!/bin/sh
set -eu
url= output=
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o|--output) output=$2; shift ;;
        https://*) url=$1 ;;
    esac
    shift
done
printf '%s\n' "$url" >> "$FIXTURE/curl.log"
metadata=https://api.github.com/repos/momics/git-peer/releases/latest
download="https://github.com/momics/git-peer/releases/download/$RELEASE_TAG"
case "$url" in
    "$metadata")
        if [ -n "$output" ]; then
            printf '{"tag_name":"%s"}\n' "$RELEASE_TAG" > "$output"
        else
            printf '{"tag_name":"%s"}\n' "$RELEASE_TAG"
        fi
        ;;
    "$download/$ASSET") cp "$FIXTURE/$ASSET" "$output" ;;
    "$download/$ASSET.sha256") cp "$FIXTURE/$ASSET.sha256" "$output" ;;
    *) exit 91 ;;
esac
MOCK
cat > "$scratch/mock/gh" <<'MOCK'
#!/bin/sh
set -eu
test "$1" = attestation && test "$2" = verify && test -f "$3"
shift 3
test "$*" = "--repo momics/git-peer --signer-workflow momics/git-peer/.github/workflows/release.yml --source-ref refs/tags/$RELEASE_TAG"
printf '%s\n' "$*" >> "$FIXTURE/gh.log"
test "${GH_VERIFY_FAIL:-0}" = 0
MOCK
chmod +x "$scratch/mock/curl" "$scratch/mock/gh"

unchanged() {
    cmp "$INSTALLED" "$scratch/original"
    cmp "$secret" "$scratch/identity.key"
    cmp "$policy" "$scratch/config.toml"
    test "$(readlink "$GIT_PEER_BIN_DIR/git-remote-git+iroh")" = git-peer
    test ! -e "$scratch/install-executed"
}

: > "$scratch/curl.log"
git peer upgrade > "$scratch/upgrade.log"
grep -q "No upgrade available" "$scratch/upgrade.log"
test "$(wc -l < "$scratch/curl.log" | tr -d ' ')" = 1
unchanged

export RELEASE_TAG="v$NEXT_VERSION"
: > "$scratch/curl.log"
git peer upgrade --check > "$scratch/upgrade.log"
grep -Fq "$RELEASE_TAG" "$scratch/upgrade.log"
test "$(wc -l < "$scratch/curl.log" | tr -d ' ')" = 1
unchanged

bundle="$scratch/${ASSET%.tar.gz}"
mkdir "$bundle"
cat > "$bundle/install.sh" <<'PAYLOAD'
#!/bin/sh
touch "$FIXTURE/install-executed"
exit 93
PAYLOAD
chmod +x "$bundle/install.sh"
ln -s git-peer "$bundle/git-remote-git+iroh"
printf 'Offline test fixture\n' > "$bundle/LICENSE"

stage_release() {
    candidate_version=$1
    candidate_has_ui=${2:-1}
    cat > "$bundle/git-peer" <<PAYLOAD
#!/bin/sh
if [ "\${1:-}" = --version ]; then
    printf '%s\\n' 'git peer $candidate_version'
    exit 0
fi
if [ "\${1:-}" = ui ] && [ "$candidate_has_ui" = 0 ]; then
    exit 2
fi
if [ "\${1:-}" = serve ]; then
    printf '%s\\n' "\$\$" > "\$FIXTURE/replacement-started"
    exec bash -c 'exec -a "\$0" "\$FIXTURE/original" "\$@"' "\$0" "\$@"
fi
exec "\$FIXTURE/original" "\$@"
PAYLOAD
    chmod +x "$bundle/git-peer"
    tar -C "$scratch" -czf "$scratch/$ASSET" "${ASSET%.tar.gz}"
    (
        cd "$scratch"
        if command -v sha256sum >/dev/null; then
            sha256sum "$ASSET"
        else
            shasum -a 256 "$ASSET"
        fi
    ) > "$scratch/$ASSET.sha256"
}

reject_upgrade() {
    expected=$1
    shift
    if git peer upgrade "$@" > "$scratch/rejected.log" 2>&1; then
        echo 'Upgrade unexpectedly succeeded' >&2
        exit 1
    fi
    grep -Fq "$expected" "$scratch/rejected.log"
    unchanged
}

stage_release "$NEXT_VERSION"
printf '%064d  %s\n' 0 "$ASSET" > "$scratch/$ASSET.sha256"
reject_upgrade 'checksum verification failed'

stage_release "$current"
reject_upgrade 'downloaded binary version does not match'

if [ "$has_ui" = 1 ]; then
    stage_release "$NEXT_VERSION" 0
    reject_upgrade 'downloaded binary lacks local UI support'
fi

stage_release "$NEXT_VERSION"
export GH_VERIFY_FAIL=1
reject_upgrade "release download failed" --verify
test -s "$scratch/gh.log"
unset GH_VERIFY_FAIL

if [ "$(uname -s)" = Linux ]; then
    export GIT_PEER_TEST_DIR="$scratch/loopback"
    mkdir "$GIT_PEER_TEST_DIR"
    cat > "$scratch/mock/systemctl" <<'MOCK'
#!/bin/sh
set -eu
case "$*" in
    '--user show-environment')
        printf 'XDG_CONFIG_HOME=%s\n' "$XDG_CONFIG_HOME"
        ;;
    '--user show git-peer.service --property=MainPID --value')
        if [ -f "$FIXTURE/new.pid" ]; then
            cat "$FIXTURE/new.pid"
        else
            cat "$FIXTURE/old.pid"
        fi
        ;;
    '--user show git-peer.service --property=ActiveState --value')
        printf '%s\n' active
        ;;
    '--user try-restart git-peer.service')
        test ! -f "$FIXTURE/new.pid"
        pid=$(cat "$FIXTURE/old.pid")
        kill "$pid"
        attempts=0
        while kill -0 "$pid" 2>/dev/null; do
            attempts=$((attempts + 1))
            test "$attempts" -lt 50
            sleep 0.1
        done
        mv "$FIXTURE/next.pid" "$FIXTURE/new.pid"
        ;;
    *) exit 92 ;;
esac
MOCK
    chmod +x "$scratch/mock/systemctl"
    "$INSTALLED" serve > "$scratch/old-listener.log" 2>&1 &
    old_pid=$!
    printf '%s\n' "$old_pid" > "$scratch/old.pid"
    attempts=0
    while [ ! -S "$XDG_DATA_HOME/git-peer/peer.sock" ]; do
        attempts=$((attempts + 1))
        if ! kill -0 "$old_pid" 2>/dev/null || [ "$attempts" -ge 50 ]; then
            cat "$scratch/old-listener.log" >&2
            exit 1
        fi
        sleep 0.1
    done
    # Keep both listeners as children of this test so cleanup can await shutdown.
    (
        while [ ! -f "$scratch/new.pid" ]; do sleep 0.1; done
        exec "$INSTALLED" serve
    ) </dev/null > "$scratch/new-listener.log" 2>&1 &
    new_pid=$!
    printf '%s\n' "$new_pid" > "$scratch/next.pid"
fi

if ! git peer upgrade --verify > "$scratch/upgrade.log"; then
    cat "$scratch/upgrade.log" >&2
    if [ -f "$scratch/new-listener.log" ]; then
        cat "$scratch/new-listener.log" >&2
    fi
    exit 1
fi
if [ "$(uname -s)" = Linux ]; then
    test "$(cat "$scratch/new.pid")" != "$old_pid"
    cmp "$scratch/new.pid" "$scratch/replacement-started"
    grep -Fxq "ready ${identity#git+iroh://} 1" "$scratch/upgrade.log"
    wait "$old_pid"
    old_pid=
    rm "$scratch/old.pid"
fi
test "$(wc -l < "$scratch/gh.log" | tr -d ' ')" = 2
cmp "$INSTALLED" "$bundle/git-peer"
cmp "$secret" "$scratch/identity.key"
cmp "$policy" "$scratch/config.toml"
test "$(git peer --version)" = "git peer $NEXT_VERSION"
test "$(git peer id)" = "$identity"
if [ "$has_ui" = 1 ]; then
    git peer ui --help >/dev/null
fi
test "$(readlink "$GIT_PEER_BIN_DIR/git-remote-git+iroh")" = git-peer
test ! -e "$scratch/install-executed"
printf '%s\n' 'Offline upgrade smoke test passed'
