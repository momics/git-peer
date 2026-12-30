# git peer

Fetch from teammates directly over iroh. Each peer serves their own repositories. Git handles history, review and integration.

[Install and run](docs/installation.md) · [Design decisions](docs/decisions.md) · [Implementation brief](BRIEF.md) · [Verification](docs/verification.md)

See [Working with teammates](docs/peer-workflows.md) for branch submissions and direct pushes to bare servers. These workflows require v0.2.0 or later on both sides.

Open the [local browser UI](docs/web-ui.md) with `git peer ui`. It’s included in default source builds and standard releases starting with v0.2.0. The sharing service runs separately.

## Install

You need Git on macOS or Linux. For the [latest release](https://github.com/momics/git-peer/releases/latest), run this in a terminal. The [installer](scripts/download.sh) downloads the matching archive, checks its SHA-256 digest and installs both Git commands in `~/.local/bin`. No Rust or administrator account is needed.

```sh
curl -fsSL https://raw.githubusercontent.com/momics/git-peer/main/scripts/download.sh | sh
```

**Upgrading a host from v0.1.0?** Follow the [upgrade steps](docs/installation.md#upgrade-from-v010). Confirm each existing checkout with `git peer repo pin <name>` before sharing it again. Your grants are preserved.

**Building from this checkout?** With stable Rust installed, run `./scripts/install.sh` instead.

Run `git peer id` to print your shareable identity link. If Git cannot find the command, run `export PATH="$HOME/.local/bin:$PATH"` and add that line to your shell profile. See [installation and background services](docs/installation.md) for other options.

## Update

```sh
git peer upgrade --check   # Show whether an update is available
git peer upgrade           # Install the latest stable release
```

Git Peer checks only when you ask. Upgrading from v0.1.2 to v0.2.0 adds the browser UI. If you have v0.1.1, run the installer above once to get the upgrade command. See [updating Git Peer](docs/installation.md#update-git-peer) for verified updates and service behavior.

## Share a repository

Bob runs `git peer id` and sends Alice the resulting identity URL. Alice verifies the public key with Bob, then runs the following commands. Replace the example URLs with the actual links.

```sh
git peer repo add ~/code/app
git peer admit 'git+iroh://<bob-key>' app --as bob
git peer repo list
git peer serve
```

Alice sends Bob the app URL from the listing. Leave the foreground server running or use `git peer install` for login startup. Anyone admitted can read the entire repository. Revoking Bob blocks new reads without deleting copies he already holds.

## Fetch and review

If Bob is starting fresh, he can clone directly while Alice is serving.

```sh
git clone 'git+iroh://<alice-key>/app'
```

If Bob already has a checkout, he can keep it and add Alice as a remote instead.

```sh
git peer add 'git+iroh://<alice-key>/app' --as alice
git fetch alice
git log --oneline main..alice/main
git diff main...alice/main
```

Fetching leaves Bob’s current branch alone. To integrate from a clean main branch, Bob can run `git merge --ff-only alice/main`. If the histories have diverged, Git stops so Bob can decide how to reconcile them.

If Bob only has Alice’s identity URL, he can discover the repositories she has shared with him.

```sh
git peer add 'git+iroh://<alice-key>' --as alice
git peer repos alice
git peer add alice/app
```

## Manage access

A saved contact has no access by default. After iroh verifies the connecting key, the server closes the connection unless that key can read at least one repository. It checks access again for each request. Revoking the last grant blocks new connections. A transfer already underway can finish.

```sh
git peer list
git peer revoke bob app
git peer repo remove app
```

Removing a registration preserves the checkout. To forget a Git remote in a checkout, use `git remote remove alice`. Adding a remote never grants reciprocal access.

### Who tried to connect?

Run `git peer activity` on the host to see the last connection attempt and count for each recent device. Use `git peer activity --denied` to find unfamiliar keys and `git peer activity --push` to review confirmed changes. [Verify a device before granting access](docs/peer-workflows.md#see-who-tried-to-connect).

## Local files

Use `git peer config path` to locate the [TOML configuration](BRIEF.md#configuration) and `git peer config edit` to edit it. Set `identity.name` to suggest a name in shared links. The default paths follow XDG conventions on macOS and Linux.

| File | Purpose |
| --- | --- |
| `~/.config/git-peer/config.toml` | Peer labels, registered paths and public keys granted read access |
| `~/.local/share/git-peer/identity.key` | Private endpoint key, owner-only. Never share this file. |
| `~/.local/share/git-peer/activity/` | Recent device keys and push receipts. Keep these records private. |

## License

git peer is available under the [MIT License](LICENSE).
