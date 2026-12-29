#!/bin/bash
set -euo pipefail
[[ $(uname -s) = Darwin ]] || { printf '%s\n' 'This fixture requires macOS.' >&2; exit 1; }
binary=${1:-target/debug/git-peer}
[[ -x $binary ]] || { printf 'Executable missing at %s\n' "$binary" >&2; exit 1; }
export fixture=$(mktemp -d /tmp/gp.XXXXXX)
trap 'if [ -f "$fixture/pid" ]; then launchctl bootout fake; fi; rm -rf "$fixture"' EXIT
export HOME="$fixture/home"
export XDG_CONFIG_HOME="$fixture/config & team"
export XDG_DATA_HOME="$fixture/data & team"
export GIT_PEER_TEST_DIR="$fixture/network"
export PATH="$fixture/bin:$PATH"
unset GIT_PEER_GIT
mkdir -p "$fixture/bin" "$GIT_PEER_TEST_DIR"
cp "$binary" "$fixture/bin/git-peer"
cp "$binary" "$fixture/original"
binary="$fixture/bin/git-peer"
ln -s git-peer "$fixture/bin/git-remote-git+iroh"
cat > "$fixture/bin/launchctl" <<'PY'
#!/usr/bin/env python3
import os, plistlib, subprocess, signal, sys, time
from pathlib import Path
root = Path(os.environ["fixture"])
pidfile = root / "pid"
jobfile = root / "job"
args = sys.argv[1:]
if args[0] == "print":
    if not pidfile.exists():
        sys.exit(113)
    with open(jobfile.read_text(), "rb") as stream:
        job = plistlib.load(stream)
    print("state = running")
    print("pid = " + pidfile.read_text())
    print("program = " + job["ProgramArguments"][0])
elif args[0] == "bootstrap":
    with open(args[2], "rb") as stream:
        job = plistlib.load(stream)
    assert job["RunAtLoad"]
    assert job["EnvironmentVariables"]["XDG_CONFIG_HOME"] == os.environ["XDG_CONFIG_HOME"]
    assert job["EnvironmentVariables"]["XDG_DATA_HOME"] == os.environ["XDG_DATA_HOME"]
    assert job["EnvironmentVariables"]["PATH"] == "/usr/bin:/bin:/usr/sbin:/sbin"
    git_path = Path(job["EnvironmentVariables"]["GIT_PEER_GIT"])
    assert git_path.is_absolute() and git_path.is_file()
    env = dict(os.environ, **job["EnvironmentVariables"])
    with open(job["StandardOutPath"], "ab") as log:
        proc = subprocess.Popen(job["ProgramArguments"], env=env, stdin=subprocess.DEVNULL,
                                stdout=log, stderr=log, start_new_session=True)
    pidfile.write_text(str(proc.pid))
    jobfile.write_text(args[2])
elif args[0] == "bootout":
    os.kill(int(pidfile.read_text()), signal.SIGTERM)
    socket = Path(os.environ["XDG_DATA_HOME"]) / "git-peer" / "peer.sock"
    for _ in range(100):
        if not socket.exists():
            break
        time.sleep(0.05)
    assert not socket.exists()
    pidfile.unlink()
elif args[:2] == ["kickstart", "-k"]:
    definition = jobfile.read_text()
    subprocess.run([__file__, "bootout", args[2]], check=True)
    subprocess.run([__file__, "bootstrap", "fake", definition], check=True)
elif args[0] not in ("enable", "kickstart"):
    sys.exit(2)
PY
chmod +x "$fixture/bin/launchctl"
repo="$fixture/repo"
git init -q "$repo"
identity=$("$binary" id)
"$binary" repo add "$repo"
peer=$(XDG_DATA_HOME="$fixture/peer-data" "$binary" id)
"$binary" admit "$peer" repo --as peer --yes
cp "$("$binary" config path)" "$fixture/original.toml"
permanent="$HOME/Library/LaunchAgents/org.git-peer.service.plist"
session="$XDG_DATA_HOME/git-peer/org.git-peer.service.plist"
"$binary" status | grep '^stopped$'
"$binary" start | grep '^ready .* 1$'
test -f "$session"
test ! -e "$permanent"
before=$(cat "$fixture/pid")
"$binary" start | grep '^ready .* 1$'
test "$(cat "$fixture/pid")" = "$before"
"$binary" install | grep '^ready .* 1$'
test -f "$permanent"
plutil -lint "$permanent"
test ! -e "$session"
test "$(cat "$fixture/pid")" != "$before"
"$binary" install | grep '^ready .* 1$'
cp "$permanent" "$fixture/login.plist"
case "$(uname -m)" in
    arm64) arch=aarch64 ;;
    x86_64) arch=x86_64 ;;
esac
bundle="git-peer-$arch-apple-darwin"
mkdir "$fixture/$bundle"
cat > "$fixture/$bundle/git-peer" <<'PEER'
#!/bin/sh
if [ "${1:-}" = --version ]; then
    echo 'git peer 99.0.0'
else
    exec "$fixture/original" "$@"
fi
PEER
chmod +x "$fixture/$bundle/git-peer"
tar -czf "$fixture/$bundle.tar.gz" -C "$fixture" "$bundle"
(cd "$fixture" && shasum -a 256 "$bundle.tar.gz" > "$bundle.tar.gz.sha256")
cat > "$fixture/bin/curl" <<'CURL'
#!/bin/sh
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o|--output) output=$2; shift ;;
        https://*) url=$1 ;;
    esac
    shift
done
case "$url" in
    */latest) printf '{"tag_name":"v99.0.0"}\n' ;;
    *) cp "$fixture/${url##*/}" "$output" ;;
esac
CURL
chmod +x "$fixture/bin/curl"
before=$(cat "$fixture/pid")
"$binary" upgrade > "$fixture/upgrade.log"
grep '^ready .* 1$' "$fixture/upgrade.log" || { cat "$fixture/upgrade.log"; exit 1; }
test "$(cat "$fixture/pid")" != "$before"
cmp "$fixture/login.plist" "$permanent"
"$binary" stop | grep '^stopped$'
"$binary" stop | grep '^stopped$'
test -f "$permanent"
launchctl bootstrap fake "$permanent"
"$binary" start | grep '^ready .* 1$'
"$binary" uninstall | grep '^unregistered$'
"$binary" uninstall | grep '^unregistered$'
test ! -e "$permanent"
"$binary" status | grep '^stopped$'
test "$identity" = "$("$binary" id)"
cmp "$fixture/original.toml" "$("$binary" config path)"
test -d "$repo/.git"
printf '%s\n' 'Mock launchd lifecycle passed'
