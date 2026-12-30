#!/usr/bin/env python3
"""Exercise recent contacts, admission and receipt review with disposable history."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

sys.dont_write_bytecode = True
from terminal import terminal


def main(binary):
    with tempfile.TemporaryDirectory(prefix="git-peer-activity-") as directory:
        root = Path(directory)
        home = root / "home"
        home.mkdir()
        roots = {
            **os.environ,
            "HOME": str(home), "XDG_CONFIG_HOME": str(root / "config"),
            "XDG_DATA_HOME": str(root / "data"),
            "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1",
            "NO_COLOR": "1", "TERM": "xterm",
        }

        def command(*args, expected=0, extra=None, cwd=home):
            result = subprocess.run(
                [binary, *args], env={**roots, **(extra or {})}, cwd=cwd,
                text=True, capture_output=True, timeout=10,
            )
            assert result.returncode == expected, (args, result)
            return result.stdout.strip()

        checkout = root / "app"
        subprocess.run(["git", "init", "-q", checkout], check=True, env=roots)
        subprocess.run(
            ["git", "-C", checkout, "-c", "user.name=Fixture",
             "-c", "user.email=fixture@example.test", "commit", "-q", "--allow-empty", "-m", "fixture"],
            check=True, env=roots,
        )
        tip = subprocess.check_output(["git", "-C", checkout, "rev-parse", "HEAD"], env=roots, text=True).strip()
        command("repo", "add", str(checkout))
        identity = command("id")

        def key(name):
            return command("id", extra={"XDG_DATA_HOME": str(root / name)}).removeprefix("git+iroh://")

        bob, other, carol, dave = (key(name) for name in ("bob", "other", "carol", "dave"))
        config = Path(command("config", "path"))
        registration = re.search(r'^registration = "(\w+)"$', config.read_text(), re.M).group(1)
        store = root / "data" / "git-peer" / "activity"
        store.mkdir(mode=0o700)
        (store / "receipts").mkdir(mode=0o700)
        now = int(time.time())
        recent = store / "recent.json"
        receipts = store / "receipts" / f"{now // 900 * 900}-0.jsonl"

        def write(path, data):
            path.write_text(json.dumps(data) + "\n")
            path.chmod(0o600)

        def peer(event, public_key, seconds, status="denied", count=1):
            return {"id": event.ljust(64, "0"), "time": now - seconds,
                    "peer": public_key, "status": status, "count": count}

        denied = peer("a1010000", bob, 10, count=3)
        unavailable = peer("b1010000", other, 5, "unavailable")
        admitted = peer("c1010000", carol, 2, "admitted")
        expired = peer("e1010000", dave, 8 * 86400)

        def snapshot(*peers):
            ordered = sorted(peers, key=lambda peer: peer["time"], reverse=True)
            write(recent, {"peers": ordered, "dropped": 0, "cleared": 0})

        snapshot(denied, unavailable, admitted, expired)
        assert [json.loads(line) for line in command("activity", "--json").splitlines()] == [
            admitted, unavailable, denied,
        ]
        assert json.loads(command("--json", "activity", "--denied")) == denied
        summary = command("activity", "--denied")
        assert len(summary.splitlines()) == 1 and f"\tdenied\t3\t{denied['id']}" in summary, summary
        assert json.loads(command("activity", "show", "a1010000", "--json")) == denied
        command("activity", "--denied", "--push", expected=2)
        command("activity", "--denied", "show", "a1010000", expected=2)
        command("activity", "--follow", expected=2)
        command("admit", "--event", "b1010000", "app", "--as", "bob", expected=1)
        command("admit", "--event", "c1010000", "app", "--as", "bob", expected=1)
        command("admit", "--event", "e1010000", "app", "--as", "bob", expected=1)
        command("admit", "--event", "a1010000", "app", "--as", "bob", "--yes", expected=2)
        command("admit", "--event", "a1010000", "app", "--as", "bob", expected=1)
        assert json.loads(command("--json", "list"))["peers"] == []

        another = peer("a10100001", dave, 0)

        def second_peer_arrives():
            snapshot(another, admitted, unavailable, denied)
            return "y"

        code, output = terminal(
            [binary, "admit", "--event", "a1010000", "app", "--as", "bob", "--push"],
            home, roots, responses=[("Does the full key match", second_peer_arrives)],
        )
        assert code == 0 and bob in output and dave not in output, output
        listed = json.loads(command("--json", "list"))
        assert listed["peers"] == [{"key": bob, "label": "bob"}]
        assert listed["grants"][0]["permission"] == "push"
        command("activity", "show", "a1010000", expected=1)
        command("revoke", "bob", "app", "--push")
        assert json.loads(command("list", "--json"))["grants"][0]["permission"] == "read"

        operation = "d1010000".ljust(64, "0")
        reference = "refs/remotes/bob/fixture"
        subprocess.run(["git", "-C", checkout, "update-ref", reference, tip], check=True, env=roots)
        receipt = {
            "operation": operation, "time": now, "repository": "app", "registration": registration,
            "peer": bob, "mode": {"Inbox": {"prefix": "bob"}},
            "updates": [{"old": "0" * len(tip), "new": tip, "reference": reference}],
        }
        write(receipts, receipt)
        detail = command("activity", "show", operation, cwd=checkout)
        assert reference in detail and tip in detail and "git show" in detail and "inbox" in detail
        assert json.loads(command("activity", "show", operation, "--json")) == receipt
        assert json.loads(command("activity", "--json", "--push")) == receipt
        command("admit", "--event", operation, "app", "--as", "bob", expected=1)

        # JSON exposes every retained receipt, including older IDs omitted from the table.
        with receipts.open("a") as stream:
            for index in range(20):
                older = {**receipt, "operation": f"{index:064x}"}
                stream.write(json.dumps(older) + "\n")
        listed_receipts = command("activity", "--json", "--push").splitlines()
        assert len(listed_receipts) == 21 and json.loads(listed_receipts[-1]) == receipt
        assert len(command("activity", "--push").splitlines()) == 20

        def peer_gets_access():
            snapshot(admitted, unavailable, peer("a3020000", dave, 0, "admitted"), denied)
            return "y"

        code, output = terminal(
            [binary, "admit", "--event", another["id"], "app", "--as", "dave"],
            home, roots, responses=[("Does the full key match", peer_gets_access)],
        )
        assert code == 1 and "changed or expired" in output, output
        assert json.loads(command("list", "--json"))["peers"] == listed["peers"]

        other_denial = peer("b1020000", other, 0)
        snapshot(other_denial, denied)
        code, output = terminal(
            [binary, "admit", "--event", other_denial["id"], "app", "--as", "other"],
            home, roots, responses=[("Does the full key match", "y")],
        )
        assert code == 0 and other in output, output
        grants = json.loads(command("list", "--json"))["grants"]
        assert {grant["permission"] for grant in grants} == {"read"} and len(grants) == 2

        tools = root / "tools"
        subprocess.run(["git", "init", "-q", tools], check=True, env=roots)
        command("repo", "add", str(tools))
        dave_denial = peer("d4010000", dave, 0)
        snapshot(dave_denial, denied)

        def grant_a_different_repository():
            command("admit", "--yes", f"git+iroh://{dave}", "tools", "--as", "dave")
            return "y"

        code, output = terminal(
            [binary, "admit", "--event", dave_denial["id"], "app", "--as", "dave", "--push"],
            home, roots, responses=[("Does the full key match", grant_a_different_repository)],
        )
        assert code == 1 and "already has a repository grant" in output, output
        grants = json.loads(command("list", "--json"))["grants"]
        assert [grant["repository"] for grant in grants if grant["key"] == dave] == ["tools"]
        command("revoke", "dave", "tools")

        def replace_registration():
            command("repo", "remove", "app")
            command("repo", "add", str(checkout))
            return "y"

        code, output = terminal(
            [binary, "admit", "--event", dave_denial["id"], "app", "--as", "dave", "--push"],
            home, roots, responses=[("Does the full key match", replace_registration)],
        )
        assert code == 1 and "registration changed" in output, output
        assert json.loads(command("list", "--json"))["grants"] == []

        command("admit", "other", "app")
        policy = config.read_bytes()
        command("activity", "clear")
        assert config.read_bytes() == policy and command("id") == identity
        assert command("activity", "--json") == ""
        assert json.loads(command("activity", "show", operation, "--json")) == receipt
        assert "original registration is unavailable" in command("activity", "show", operation, cwd=checkout)
        assert subprocess.check_output(["git", "-C", checkout, "rev-parse", reference], env=roots, text=True).strip() == tip

    print("Recent peer and push receipt CLI smoke test passed")


if __name__ == "__main__":
    project = Path(__file__).resolve().parents[1]
    main(Path(sys.argv[1]).absolute() if len(sys.argv) > 1 else project / "target/debug/git-peer")
