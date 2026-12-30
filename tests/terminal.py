#!/usr/bin/env python3
"""Exercise the CLI through an isolated pseudo-terminal and through pipes."""

import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import shutil
from shlex import quote as shlex_quote
import struct
import subprocess
import sys
import tempfile
import termios
import time


def terminal(command, cwd, env, width=80, responses=()):
    master, slave = pty.openpty()
    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, width, 0, 0))
        process = subprocess.Popen(command, cwd=cwd, env=env, stdin=slave, stdout=slave, stderr=slave)
    finally:
        os.close(slave)
    data = bytearray()
    responses = list(responses)
    deadline = time.monotonic() + 10
    try:
        while select.select([master], [], [], max(0, deadline - time.monotonic()))[0]:
            try:
                chunk = os.read(master, 8192)
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                break
            if not chunk:
                break
            data.extend(chunk)
            if responses and responses[0][0].encode() in data:
                _, answer = responses.pop(0)
                if callable(answer):
                    answer = answer()
                os.write(master, (answer + "\n").encode())
        code = process.wait(timeout=max(0.1, deadline - time.monotonic()))
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        os.close(master)
    return code, data.decode().replace("\r\n", "\n")


def executable(path, text):
    path.write_text("#!/bin/sh\nset -eu\n" + text)
    path.chmod(0o755)


def main(binary):
    with tempfile.TemporaryDirectory(prefix="git-peer-tty-") as directory:
        root = Path(directory)
        home = root / "home"
        home.mkdir()
        bin_dir = root / "bin"
        bin_dir.mkdir()
        executable(bin_dir / "launchctl", "exit 1\n")
        executable(
            bin_dir / "systemctl",
            """
case "$*" in
    '--user show-environment') printf 'XDG_CONFIG_HOME=%s\\n' "$XDG_CONFIG_HOME" ;;
    '--user show git-peer.service --property=ActiveState --value') echo inactive ;;
    '--user is-enabled git-peer.service') echo disabled; exit 1 ;;
    *) exit 99 ;;
esac
""",
        )
        env = {
            **os.environ,
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(root / "config"),
            "XDG_DATA_HOME": str(root / "data"),
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
            "NO_COLOR": "1",
            "TERM": "xterm",
            "PATH": f"{bin_dir}:{os.environ['PATH']}",
        }

        def tty(*args, expected=0, cwd=home, width=80, extra=None):
            code, output = terminal([binary, *args], cwd, {**env, **(extra or {})}, width)
            assert code == expected, (args, code, output)
            assert "\x1b" not in output, output
            return output

        def pipe(*args, input=None, cwd=home, extra=None):
            return subprocess.run(
                [binary, *args], cwd=cwd, env={**env, **(extra or {})},
                text=True, input=input, capture_output=True, timeout=10,
            )

        welcome = tty()
        assert "Share a checkout" in welcome and "git peer id" in welcome, welcome
        assert not (root / "data").exists()
        help_text = tty("--help")
        for heading in ("Identity", "Peers", "Repositories", "Service", "Configuration"):
            assert heading in help_text, help_text
        assert "Usage: git peer" in help_text and "--yes" not in help_text, help_text
        assert "git peer add alice/app" in tty("add", "--help")

        assert "No peers are saved" in tty("list")
        assert "No repositories" in tty("repo", "list")
        assert tty("--plain", "list") == ""
        assert pipe("list").stdout == ""

        identity = pipe("id").stdout.strip()
        assert identity.startswith("git+iroh://"), identity
        assert "Autostart" in tty()
        url = f"{identity}/app?name=alice"
        failure = tty("add", url, expected=1)
        assert f"git clone '{identity}/app'" in failure, failure
        assert "Peer alice:" not in failure and "Save this verified key" not in failure
        assert "Detail:" not in failure
        assert pipe("list").stdout == ""
        verbose = tty("--verbose", "add", url, expected=1)
        assert "Detail:" in verbose, verbose

        git = shutil.which("git", path=env["PATH"])
        assert git
        checkout = root / "app"
        subprocess.run([git, "init", "-q", checkout], check=True, env=env)
        executable(
            bin_dir / "git",
            f"""
if [ "${{1:-}}" = remote ] && [ "${{2:-}}" = add ]; then
    echo 'fixture remote add failed' >&2
    exit 48
fi
exec {shlex_quote(git)} "$@"
""",
        )
        failure = tty("--yes", "add", url, cwd=checkout, expected=1)
        assert "saved contact" in failure and "could not add" in failure, failure
        assert pipe("list").stdout.startswith("peer\talice\t")
        (bin_dir / "git").unlink()

        assert "Did you mean" in tty("repos", "alcie", expected=1)
        listing = tty("list", width=28)
        assert "PUBLIC KEY" in listing and "alice" in listing, listing
        assert tty("--plain", "list") == pipe("list").stdout
        assert tty("--quiet", "repo", "add", ".", cwd=checkout) == ""
        assert "already registered" in tty("repo", "add", ".", cwd=checkout)
        assert f"{identity}/app" in tty("repo", "list")
        assert "no readers" in tty("status")

        clipboard = root / "clipboard"
        for name in ("pbcopy", "wl-copy"):
            executable(bin_dir / name, 'cat > "$FIXTURE_CLIPBOARD"\n')
        copies = {"FIXTURE_CLIPBOARD": str(clipboard)}
        assert pipe("id", "--copy", extra=copies).stdout.strip() == identity
        assert clipboard.read_text() == identity
        repo_url = f"{identity}/app"
        assert pipe("repo", "url", "app", "--copy", extra=copies).stdout.strip() == repo_url
        assert clipboard.read_text() == repo_url
        nested = checkout / "nested"
        nested.mkdir()
        share = json.loads(pipe("--json", "share", cwd=nested).stdout)
        assert share["url"] == repo_url and share["name"] == "app", share
        no_identity = root / "uninitialized"
        result = pipe("share", cwd=checkout, extra={"XDG_DATA_HOME": str(no_identity)})
        assert result.returncode == 1 and not no_identity.exists(), result
        repo_json = json.loads(pipe("repo", "list", "--json").stdout)
        assert repo_json["repositories"][0]["url"] == repo_url
        status = json.loads(pipe("status", "--json").stdout)
        assert status["public_key"] == identity.removeprefix("git+iroh://"), status

        code, result = terminal(
            [binary, "admit"], checkout, env,
            responses=[("Choose a number", "1"), ("Which repository?", "1"),
                       ("Grant alice", "y")],
        )
        assert code == 0 and "Granted alice read access" in result, result
        code, result = terminal(
            [binary, "add"], home, env,
            responses=[("Paste an identity", identity), ("Local peer label", "other-alias")],
        )
        assert code == 0 and 'Saved contact "other-alias"' in result, result
        assert "other-alias" in pipe("list").stdout

        helper = bin_dir / "git-remote-git+iroh"
        helper.symlink_to(binary)
        result = subprocess.run(
            [helper, "alice", f"{identity}/app"], env=env, cwd=home,
            text=True, input="capabilities\n", capture_output=True, check=True, timeout=10,
        )
        assert result.stdout == "connect\n\n" and not result.stderr, result

    print("Terminal smoke test passed")


if __name__ == "__main__":
    project = Path(__file__).resolve().parents[1]
    main(Path(sys.argv[1]).absolute() if len(sys.argv) > 1 else project / "target/debug/git-peer")
