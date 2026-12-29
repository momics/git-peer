# Verification

Run the following from the repository root with Git and stable Rust. The integration suite needs permission to open loopback UDP and local Unix sockets.

```sh
cargo fmt --check
cargo build --locked
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
sh tests/cli.sh
sh tests/upgrade.sh
sh tests/smoke.sh
```

The shell suites create disposable identities, repositories and Git entry points. The transport suite uses real iroh connections with a temporary address directory (`GIT_PEER_TEST_DIR`) in place of public discovery and relays. Keep this variable unset in normal use.

The initial macOS run verified native clone, direct URLs, discovery filtered by grants, live access changes, endpoint reuse, rejected pushes and recovery from invalid configuration. A fetch into a diverged checkout preserved local heads, tags, index and working files. The packaged installer was exercised in a temporary directory.

## Before the first release

- On separate machines with default networking, follow the README. Verify discovery, clone, fetch and revocation across networks. Stop the serving peer and check the offline error. Repeat behind a network that requires relaying.
- Test login startup in disposable macOS and Linux user sessions. Run `git peer install` twice, log out and back in, then check `git peer status` and fetch from another machine. Verify `stop`, `start` and repeated `uninstall`. Confirm the identity and grants survive, and that no listener returns on the next login.
- Verify each published archive on its target platform. Confirm the Git helper is on PATH and that upgrading preserves existing configuration.

These checks require real hosts or login sessions. Passing the local suite alone does not establish release readiness.

Hosted CI exercises x86-64 Linux and Intel macOS. Local verification also covered Apple silicon and arm64 Linux in Docker. Run the same suite on both architectures when changing transport or packaging.
