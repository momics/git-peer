# Install Git Peer

Git Peer requires macOS or Linux and system Git. Service management uses the
current user's launchd GUI session on macOS and systemd user manager on Linux.
Each user runs one listener for all their registered repositories. An account
without a service manager session can still run the listener in the foreground.

## Quick install

Run the [one-line installer](../README.md#install) or download [the script](../scripts/download.sh), inspect it and run `sh download.sh`. It selects the latest release for Apple silicon, Intel Mac, or glibc Linux on arm64 or x86-64. If you already share repositories, follow the upgrade steps below.

To install a specific release, set `version` to an existing release tag.

```sh
version=v0.2.0
curl -fsSLo download.sh "https://raw.githubusercontent.com/momics/git-peer/$version/scripts/download.sh"
sh download.sh "$version"
```

For releases with GitHub build attestations, an authenticated GitHub CLI can
verify that the archive came from the release workflow for the selected tag.

```sh
sh download.sh --verify "$version"
```

## Update Git Peer

```sh
git peer upgrade --check
git peer upgrade
```

The first command reports the installed and latest stable versions without installing anything. The second downloads a newer release for your platform, checks its SHA-256 checksum and replaces the installed executable in place. It keeps the Git helper link, identity, configuration, repositories and grants. Running it again when up to date leaves everything alone.

Upgrading from v0.1.2 to v0.2.0 installs the [local browser UI](web-ui.md) with the CLI. Start it with `git peer ui` when you want a browser session. To keep a CLI-only installation, [rebuild from source with default features disabled](#build-from-source) when updating.

For GitHub build attestation verification, use `git peer upgrade --verify` with an authenticated GitHub CLI. A failed verification stops the update.

Run the command with the same `XDG_DATA_HOME` as your service if you customized it. A running background service restarts after installation, which can interrupt active transfers. A stopped service stays stopped. If you run `git peer serve` in a terminal, restart it yourself after upgrading.

**Coming from v0.1.1?** Run the [installer](#quick-install) once to get the upgrade command. If you run a background service, stop and start it after that first install. For v0.1.0 follow the migration below.

## Upgrade from v0.1.0

Readers can simply rerun the installer. On a Mac or Linux machine that **serves** repositories, follow these steps.

Before upgrading, keep a private backup of the file shown by `git peer config path`. If you roll back to v0.1.0, restore that version’s configuration before starting it. It cannot read the new pin fields. Review the restored grants before serving.

1. Stop a foreground listener with Ctrl-C. If you use the background service, run `git peer uninstall` to unregister it. Your identity and grants stay on disk.
2. Run the installer above, then `git peer repo list`. Existing registrations show `unavailable` instead of a share URL until you confirm them.
3. Check each displayed path and confirm the checkout is the one you intended to share. For a registration named `app`, run `git peer repo pin app`. Repeat for each existing repository. This preserves its grants.
4. Run `git peer repo list` again to see the share URLs. Resume with `git peer serve`, `git peer start`, or `git peer install` for login startup.

New registrations are pinned automatically. If you replace a checkout, remove its registration and add it again. Re-admit readers individually.

## Manual release archive

Download the archive and matching `.sha256` file from the same [release](https://github.com/momics/git-peer/releases).
On Linux, the GNU archive requires glibc. The release builds use Ubuntu 22.04
for x86-64 and Ubuntu 24.04 for arm64.

In the download directory, set `target` to match the archive name. This example uses Apple silicon. On Linux you can substitute `sha256sum -c` for `shasum -a 256 -c`.

```sh
target=aarch64-apple-darwin
shasum -a 256 -c "git-peer-$target.tar.gz.sha256"
```

To check the build attestation on a manually downloaded archive, run this
command before extracting it. Set `version` to the tag you downloaded from.

```sh
gh attestation verify "git-peer-$target.tar.gz" --repo momics/git-peer \
  --signer-workflow momics/git-peer/.github/workflows/release.yml \
  --source-ref "refs/tags/$version"
```

After verification succeeds, extract and install the archive.

```sh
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

The source installer builds with the local browser UI by default. To install a CLI-only build, compile it with default features disabled and pass the binary to the installer.

```sh
cargo build --release --locked --no-default-features
./scripts/install.sh ./target/release/git-peer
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

The sharing service never starts the browser UI. Open it separately with `git peer ui`.

To start serving immediately and also start at future logins, run
`git peer install`. `git peer stop` stops the current listener and preserves the
login registration. `git peer uninstall` stops and unregisters the background
service. Configuration, identity, grants, repository files, and installed
executables are kept.

The service captures absolute paths to the installed executable, config root,
data root, and Git executable when first registered. It uses a fixed system PATH.
To select a custom Git, set `GIT_PEER_GIT` to its absolute path before registration. Login
sessions can then locate the same configuration, private key, and system Git
without loading your shell startup file. Set any custom `XDG_CONFIG_HOME` and
`XDG_DATA_HOME` before first starting the service and keep them set when using
Git Peer. To change the service paths, uninstall it before registering again.

Run `git peer config path` to locate your configuration. The default is
`~/.config/git-peer/config.toml`. On macOS, if the default config root is
unwritable, `XDG_CONFIG_HOME` is unset and no Git Peer directory exists there, Git Peer can use
`~/Library/Application Support/git-peer/config.toml`. An explicit absolute
`XDG_CONFIG_HOME` takes precedence. If both directories exist, the CLI defaults
to the one under `~/.config` while an installed service keeps its original path.
Set `XDG_CONFIG_HOME` explicitly when moving the configuration and re-register
the service to use the same path. The default private key is in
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
