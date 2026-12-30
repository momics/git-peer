#!/usr/bin/env python3
"""Exercise the local browser API with disposable repositories and two iroh identities."""

from contextlib import contextmanager
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import select
import subprocess
import sys
import tempfile
import time
from urllib.parse import urlsplit


@contextmanager
def background(env, cwd, *args):
    with subprocess.Popen(
        ["git", "peer", *args], env=env, cwd=cwd,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    ) as process:
        try:
            yield process
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


class Session:
    def __init__(self, process):
        ready, _, _ = select.select([process.stdout], [], [], 15)
        assert ready, "browser launch timed out"
        launch = urlsplit(process.stdout.readline().strip())
        assert launch.scheme == "http" and launch.hostname == "127.0.0.1" and launch.port, (
            "expected a loopback launch URL from the web-ui build"
        )
        assert launch.path == "/" and not launch.query and launch.fragment
        self.host = launch.netloc
        self.origin = f"http://{self.host}"
        self.secret = launch.fragment
        self.token = None

    def request(self, method, path, *, status=200, body=None, headers=None):
        conn = HTTPConnection(self.host, timeout=30)
        try:
            conn.request(method, path, body=body, headers=headers or {})
            response = conn.getresponse()
            data = response.read()
            assert response.status == status, (method, path, response.status, status)
            return response.headers, data
        finally:
            conn.close()

    def post(self, path, value, *, status=200, origin=True, headers=None):
        request_headers = {"Content-Type": "application/json"}
        if origin:
            request_headers["Origin"] = self.origin
        if self.token:
            request_headers["Authorization"] = f"Bearer {self.token}"
        request_headers.update(headers or {})
        _, data = self.request(
            "POST", path, body=json.dumps(value), headers=request_headers, status=status,
        )
        return json.loads(data)

    def api(self, op, *, status=200, **args):
        return self.post("/api", {"op": op, **args}, status=status)

    def bootstrap(self):
        self.token = self.post("/bootstrap", {"secret": self.secret}).get("token")
        assert self.token and self.token != self.secret, "expected a separate browser token"

    def check_access(self):
        headers, _ = self.request("GET", "/")
        csp = {directive.strip() for directive in headers["Content-Security-Policy"].split(";")}
        assert {"default-src 'none'", "script-src 'self'", "frame-ancestors 'none'"} <= csp
        assert headers["Cache-Control"] == "no-store"
        assert headers["Referrer-Policy"] == "no-referrer"
        self.request("GET", "/", headers={"Host": "elsewhere.invalid"}, status=403)
        self.request("GET", "/api", status=405)
        self.api("snapshot", status=401)
        bootstrap = {"secret": self.secret}
        self.post("/bootstrap", bootstrap, origin=False, status=403)
        self.post("/bootstrap", bootstrap, headers={"Origin": "http://elsewhere.invalid"}, status=403)
        self.post("/bootstrap", {"secret": "invalid"}, status=401)
        self.bootstrap()
        self.post("/bootstrap", bootstrap, status=401)
        self.post("/api", {"op": "snapshot"}, headers={"Authorization": "Bearer invalid"}, status=401)
        self.post("/api", {"op": "snapshot"}, headers={"Origin": "http://elsewhere.invalid"}, status=403)
        self.post("/api", "x" * (64 * 1024 + 1), status=413)


def run(root, binary):
    for name in ("home", "bin", "network"):
        (root / name).mkdir()
    for name in ("git-peer", "git-remote-git+iroh"):
        (root / "bin" / name).symlink_to(binary)
    common = {
        **{key: value for key, value in os.environ.items() if not key.startswith("GIT_")},
        "HOME": str(root / "home"),
        "PATH": f"{root / 'bin'}{os.pathsep}{os.environ['PATH']}",
        "GIT_PEER_TEST_DIR": str(root / "network"),
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_AUTHOR_NAME": "Fixture",
        "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
        "GIT_COMMITTER_NAME": "Fixture",
        "GIT_COMMITTER_EMAIL": "fixture@example.invalid",
    }

    def environment(peer):
        return {
            **common, "XDG_CONFIG_HOME": str(root / peer / "c"),
            "XDG_DATA_HOME": str(root / peer / "d"),
        }

    def git(env, cwd, *args):
        result = subprocess.run(
            ["git", *args], env=env, cwd=cwd, text=True, stderr=subprocess.PIPE, timeout=20,
            stdout=subprocess.PIPE,
        )
        assert result.returncode == 0, (args, result.stderr)
        return result.stdout.strip()

    host, reader = environment("a"), environment("b")
    project, checkout = root / "project", root / "checkout"
    git(host, root, "init", "-q", "-b", "main", str(project))
    git(reader, root, "init", "-q", "-b", "main", str(checkout))
    host_link = git(host, project, "peer", "id")
    reader_link = git(reader, checkout, "peer", "id")
    reader_key = urlsplit(reader_link).netloc

    with background(host, project, "ui", "--no-open") as process:
        ui = Session(process)
        ui.check_access()
        initial = ui.api("snapshot")
        assert initial["identity"]["url"] == host_link and initial["repositories"] == []
        stale = root / "stale-registration"
        git(host, root, "init", "-q", str(stale))
        old_preview = ui.api("register-preview", path=str(stale))
        stale.rename(root / "old-registration")
        git(host, root, "init", "-q", str(stale))
        ui.api(
            "register", path=old_preview["path"], name="stale-registration",
            target_revision=old_preview["target_revision"], revision=initial["revision"], status=409,
        )
        assert ui.api("snapshot")["repositories"] == []
        preview = ui.api("register-preview", path=str(project))
        ui.api(
            "register", path=preview["path"], name="project", revision=initial["revision"],
            target_revision=preview["target_revision"],
        )
        registered = ui.api("snapshot")
        assert [repo["name"] for repo in registered["repositories"]] == ["project"]
        assert registered["grants"] == []

        git(host, project, "peer", "add", reader_link, "--as", "reader", "--yes")
        grant = {"repo": "project", "identity": "reader", "mode": "read"}
        ui.api("grant", **grant, confirmed_key=reader_key, revision=registered["revision"], status=409)
        refreshed = ui.api("snapshot")
        assert refreshed["grants"] == []
        revision = refreshed["revision"]
        ui.api("grant", **grant, confirmed_key=reader_key[:8], revision=revision, status=400)
        assert ui.api("grant", **grant, confirmed_key=reader_key, revision=revision)["mode"] == "read"
        assert json.loads(git(host, project, "peer", "list", "--json"))["grants"][0]["permission"] == "read"

        # Stage a literal path through the API and verify the resulting commit through Git.
        filename = "notes & plans.txt"
        (project / filename).write_text("First draft\n", encoding="utf-8")
        detail = ui.api("git-detail", repo="project")
        assert detail["head"] is None and detail["files"][0]["path"] == filename
        target = {
            "repo": "project", "head": None, "expected_branch": "main",
            "revision": ui.api("snapshot")["revision"], "expected_index": detail["index_revision"],
        }
        ui.api("git-stage", **target, stage=True, path=filename)
        assert git(host, project, "diff", "--cached", "--name-only") == filename
        target["expected_index"] = ui.api("git-detail", repo="project")["index_revision"]
        terminal_file = project / "terminal.txt"
        terminal_file.write_text("Changed in the terminal\n", encoding="utf-8")
        git(host, project, "add", terminal_file.name)
        ui.api("git-commit", **target, message="Stale browser index", status=409)
        git(host, project, "rm", "--cached", terminal_file.name)
        terminal_file.unlink()
        target["expected_index"] = ui.api("git-detail", repo="project")["index_revision"]
        commit = ui.api("git-commit", **target, message="Initial browser commit")["head"]
        assert commit == git(host, project, "rev-parse", "HEAD")
        target["expected_index"] = ui.api("git-detail", repo="project")["index_revision"]
        ui.api("git-commit", **target, message="Stale browser commit", status=400)
        assert git(host, project, "show", f"HEAD:{filename}") == "First draft"

        with background(host, project, "serve") as listener:
            control = Path(host["XDG_DATA_HOME"]) / "git-peer" / "peer.sock"
            deadline = time.monotonic() + 15
            while not control.is_socket():
                assert listener.poll() is None and time.monotonic() < deadline, "peer listener failed to start"
                time.sleep(0.05)

            with background(reader, checkout, "ui", "--no-open") as reader_process:
                other = Session(reader_process)
                other.bootstrap()
                other.api(
                    "save-peer", identity=host_link, label="host", confirmed_key=urlsplit(host_link).netloc,
                    revision=other.api("snapshot")["revision"],
                )
                discovery = other.api("discover", peer="host")
                assert [repo["name"] for repo in discovery["repositories"]] == ["project"]
                share = discovery["repositories"][0]["url"]
                state = other.api("snapshot")
                assert state["checkout_selector"]
                stale = root / "stale-connection"
                git(reader, root, "init", "-q", str(stale))
                old_preview = other.api("connect-preview", path=str(stale), identity=share, label="host")
                stale.rename(root / "old-connection")
                git(reader, root, "init", "-q", str(stale))
                other.api(
                    "connect", path=old_preview["path"], identity=share, label="host",
                    confirmed_key=discovery["key"], revision=state["revision"],
                    target_revision=old_preview["target_revision"], status=409,
                )
                assert git(reader, stale, "remote") == ""
                preview = other.api("connect-preview", path=str(checkout), identity=share, label="host")
                connection = other.api(
                    "connect", path=preview["path"], identity=share, label="host",
                    confirmed_key=discovery["key"], revision=state["revision"],
                    target_revision=preview["target_revision"],
                )
                other.api(
                    "git-fetch", repo=state["checkout_selector"], remote="host",
                    url=connection["url"], revision=other.api("snapshot")["revision"],
                )
                assert git(reader, checkout, "rev-parse", "refs/remotes/host/main") == commit
                assert git(reader, checkout, "status", "--porcelain") == ""

                clone = other.api(
                    "clone", path=str(root / "clone"), identity=share,
                    revision=other.api("snapshot")["revision"],
                )
                assert Path(clone["path"]) == root / "clone"
                assert other.api("git-detail", repo=clone["selector"])["head"] == commit
                other.api("git-detail", repo=clone["path"], status=400)

                # The host must opt in before Git can send a branch to its inbox.
                submission_grant = ui.api(
                    "grant", repo="project", identity="reader", confirmed_key=reader_key,
                    mode="push", revision=ui.api("snapshot")["revision"],
                )
                assert submission_grant["mode"] == "push"
                git(reader, checkout, "switch", "-c", "main", "--track", "host/main")
                git(reader, checkout, "commit", "--allow-empty", "-m", "Browser submission")
                tip = git(reader, checkout, "rev-parse", "HEAD")
                push = {
                    "repo": state["checkout_selector"], "remote": "host", "url": connection["url"],
                    "branch": "main", "head": tip, "revision": other.api("snapshot")["revision"],
                }
                submitted = other.api("git-push", **push, expected_mode=None)
                inbox = "refs/remotes/reader/main"
                assert submitted["mode"] == "inbox" and submitted["tip"] == tip
                assert git(host, project, "rev-parse", inbox) == tip
                assert git(host, project, "rev-parse", "refs/heads/main") == commit
                assert git(reader, checkout, "rev-parse", "refs/remotes/host/main") == commit

                # A terminal pin change invalidates a push confirmed for the previous mode.
                git(reader, checkout, "commit", "--allow-empty", "-m", "Unsubmitted change")
                push["head"] = git(reader, checkout, "rev-parse", "HEAD")
                git(reader, checkout, "peer", "push-mode", "host", "--write", "--yes")
                other.api("git-push", **push, expected_mode="inbox", status=409)
                assert git(host, project, "rev-parse", inbox) == tip

        result = ui.api(
            "revoke", repo="project", key=reader_key, confirmed_key=reader_key,
            revision=ui.api("snapshot")["revision"],
        )
        assert result["changed"] and result["mode"] is None
        assert json.loads(git(host, project, "peer", "list", "--json"))["grants"] == []


if __name__ == "__main__":
    target = Path(os.environ.get("CARGO_TARGET_DIR", Path(__file__).resolve().parents[1] / "target"))
    binary = Path(sys.argv[1]) if len(sys.argv) > 1 else target / "debug" / "git-peer"
    # Keep the Unix socket path below the limit on both supported platforms.
    with tempfile.TemporaryDirectory(prefix="gp-web-", dir="/tmp") as directory:
        run(Path(directory).resolve(), binary.resolve(strict=True))
    print("Local web UI smoke test passed")
