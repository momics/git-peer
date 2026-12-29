# Install Git Peer

Git Peer requires macOS or Linux and system Git. Service management uses the
current user's launchd GUI session on macOS and systemd user manager on Linux.
Each user runs one listener for all their registered repositories. An account
without a service manager session can still run the listener in the foreground.

## Quick install

Run the [one-line installer](../README.md#install) or download [the script](../scripts/download.sh), inspect it and run `sh download.sh`. It selects the latest release for Apple silicon, Intel Mac, or glibc Linux on arm64 or x86-64. Repeat to upgrade. If a background service is running, run `git peer stop` and `git peer start` after upgrading.

## Manual release archive

Download the archive and matching `.sha256` file from the same [release](https://github.com/momics/git-peer/releases). The checksum detects corruption. Both files come from GitHub, so this check still requires trust in the release publisher.
On Linux, the GNU archive requires glibc. The release builds use Ubuntu 22.04
for x86-64 and Ubuntu 24.04 for arm64.

In the download directory, set `target` to match the archive name. This example uses Apple silicon. On Linux you can substitute `sha256sum -c` for `shasum -a 256 -c`.

```sh
target=aarch64-apple-darwin
shasum -a 256 -c "git-peer-$target.tar.gz.sha256" &&
  tar -xzf "git-peer-$target.tar.gz" &&
  "./git-peer-$target/install.sh"
```

## Build from source

Use a current stable Rust toolchain and system Git.

```sh
git clone https://github.com/momics/git-peer.git
cd git-peer
./scripts/install.sh
```

Both methods install `git-peer` and the `git-remote-git+iroh` symlink in
`~/.local/bin`. Set `GIT_PEER_BIN_DIR` to an absolute directory to use another
location. Add the chosen directory to your shell's `PATH`. For the default
location, add this line to your shell startup file.

```sh
export PATH="$HOME/.local/bin:$PATH"
```

In a new shell, verify the key and helper discovery.

```sh
git peer id
command -v git-remote-git+iroh
```

## Run the listener

```sh
git peer serve      # foreground, stop with Ctrl-C
git peer start      # background for this session
git peer status     # ready with endpoint key and repo count, or stopped
git peer stop       # stop the background listener
```

To start serving immediately and also start at future logins, run
`git peer install`. `git peer stop` stops the current listener and preserves the
login registration. `git peer uninstall` stops and unregisters the background
service. Configuration, identity, grants, repository files, and installed
executables are kept.

The service captures absolute paths to the installed executable, config root,
data root, and executable search directories when first registered. Login
sessions can then locate the same configuration, private key, and system Git
without loading your shell startup file. Set any custom `XDG_CONFIG_HOME` and
`XDG_DATA_HOME` before first starting the service and keep them set when using
Git Peer. To change the service paths, uninstall it before registering again.

The default configuration file is `~/.config/git-peer/config.toml`. Use
`git peer config path` to see the resolved path. The default private key is in
`~/.local/share/git-peer/identity.key`. If startup fails, Git Peer reports recent
service logs when available. Logs are available through
`journalctl --user -u git-peer.service` on Linux and at
`$XDG_DATA_HOME/git-peer/service.log` on macOS, with
`~/.local/share` as the default data root.

On macOS, the lifecycle smoke test requires Python 3 and local socket access.
It uses a temporary home and a stubbed launchd to exercise registration, login
startup, status, stop, and uninstall.

```sh
cargo build --locked
tests/service-macos.sh
```
