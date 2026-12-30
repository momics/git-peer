# Verification

Run the following from the repository root with Git and stable Rust. The integration suite needs permission to open loopback UDP and local Unix sockets.

```sh
cargo fmt --check
cargo build --locked
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo check --locked --no-default-features
sh tests/cli.sh
sh tests/upgrade.sh
sh tests/smoke.sh
sh tests/doctor-completions.sh
sh tests/push-policy.sh
sh tests/push.sh
python3 tests/terminal.py
python3 tests/activity.py
python3 tests/web-ui.py
```

The shell suites create disposable identities, repositories and Git entry points. The transport suite uses real iroh connections with a temporary address directory (`GIT_PEER_TEST_DIR`) in place of public discovery and relays. Keep this variable unset in normal use.

The initial macOS run verified native clone, direct URLs, discovery filtered by grants, live access changes, endpoint reuse, rejected pushes and recovery from invalid configuration. A fetch into a diverged checkout preserved local heads, tags, index and working files. The packaged installer was exercised in a temporary directory.

## Before a release

- On separate machines with default networking, follow the README. Verify discovery, clone, fetch and revocation across networks. Stop the serving peer and check the offline error. Repeat behind a network that requires relaying.
- Test login startup in disposable macOS and Linux user sessions. Run `git peer install` twice, log out and back in, then check `git peer status` and fetch from another machine. Verify `stop`, `start` and repeated `uninstall`. Confirm the identity and grants survive, and that no listener returns on the next login.
- Verify each release archive on its target platform. Confirm the Git helper is on PATH and that upgrading from v0.1.2 preserves existing configuration and adds `git peer ui`. Check that starting the sharing service leaves browser startup to `git peer ui`.

These checks require real hosts or login sessions. Passing the local suite alone does not establish release readiness.

Hosted CI exercises x86-64 Linux and Intel macOS. Local verification also covered Apple silicon and arm64 Linux in Docker. Run the same suite on both architectures when changing transport or packaging.

## Verify both push destinations

Run `sh tests/push-policy.sh` and `sh tests/push.sh` after building. The tests use disposable repositories. For a two-device check, follow [Working with teammates](peer-workflows.md) with a fresh checkout for submissions and a separate bare server for direct writes.

1. Start with read access. Verify that a fetch works and a push fails. Enable submissions and push a topic branch from a named remote without configuring a mode.
2. On the host, compare `git rev-parse bob/topic` with the submitted commit. Check that the host’s branch, index and working files did not change. On the sender, verify that `git ls-remote alice` omits Bob’s refs and the inbox URL exposes his own submission.
3. On the bare server, grant direct writes. Push a branch and tag together, then compare the actual server refs with the client. Check the activity receipt for each accepted update.
4. Switch the bare server grant to submissions. Check that the sender stops before changing any refs until the new destination is confirmed. Revoke access and verify that both reads and pushes fail.
