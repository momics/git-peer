# git peer

Fetch directly from teammates over iroh. One endpoint serves many repositories. Each developer decides what lands on their branches.

## Scope

Keep daily work in Git. Use Git Peer for identity, sharing, permissions and service management. On the host, show recent authenticated devices and confirmed ref updates. Leave commit history, diffs and integration to Git. Keep local CI and graphical controls outside this iteration.

## Install and run

Ship both Git entry points together on PATH. Document a clean install from source and provide prebuilt release archives. Verify `git peer id` and helper discovery on a clean machine.

- `serve` runs in the foreground. `start`, `stop` and `status` manage the background process. Report readiness, endpoint key, repository count and failures.
- `install` registers a per-user service, starts it now and enables login startup. `uninstall` stops and unregisters it, preserving keys, config and repositories. Use launchd on macOS and systemd user units on Linux. Make repeated commands safe and prevent duplicate listeners.

## Configuration

Use one user-editable TOML file at `$XDG_CONFIG_HOME/git-peer/config.toml` (default `~/.config/git-peer/config.toml`). Keep the private key separately at `$XDG_DATA_HOME/git-peer/identity.key` (default `~/.local/share/git-peer/identity.key`), owner-only (0600). Never regenerate an unreadable key. `git peer config path` prints the resolved config path. `git peer config edit` opens it in $EDITOR. Pin absolute paths at service installation so login and shell sessions agree.

```toml
[identity]
name = "alice"

[peers]
bob = "<bob-public-key>"

[repos.app]
path = "/Users/alice/code/app"
read = ["<bob-public-key>"]
```

CLI commands accept labels and persist grants by key. Write atomically. Reload edits without restarting and deny new requests on invalid configuration until repaired.

## First exchange

Bob sends Alice the link printed by `git peer id`. Alice verifies Bob’s key and accepts the suggested local label once.

```sh
# Alice registers two repositories and grants Bob access to one
git peer repo add ~/code/app
git peer repo add ~/code/tools
git peer admit 'git+iroh://<bob-key>' app --as bob
git peer serve
```

```sh
# Bob, inside his existing app checkout
git peer add 'git+iroh://<alice-key>/app?name=alice'
git fetch alice
git log --oneline main..alice/main
git merge --ff-only alice/main     # optional, from main
```

Bob can also start with Alice’s identity link. `git peer add 'git+iroh://<alice-key>?name=alice'` saves a contact. `git peer repos alice` lists only app and its URL. `git peer add alice/app` attaches it as a remote. Neither path grants Alice access to Bob’s code.

## Identity and access

- Generate one persistent endpoint key per user per machine. Keep secrets, contacts, repository registrations and grants in user-owned storage outside checkouts.
- The host chooses each repository name, defaulting to the directory name. Allow `repo add <path> --as <name>`. Reject collisions. Resolve exact registered names only, never peer-supplied paths.
- `id` prints an identity link. `repo list` shows local names, paths and share links. A link suggests a label via optional `?name=`. Show the key on first use, allow `--as`, validate names and never silently rebind a label. Save the canonical remote URL without the query.
- `list` shows contacts and grants. `admit <peer> <repo>` grants the verified key read access to that whole repository. Default deny. Check each discovery and fetch request. Keep unknown and unauthorized repositories indistinguishable.
- `revoke <peer> <repo>` blocks new reads immediately. `repo remove <name>` stops sharing and clears grants without deleting files. Apply changes while serving. Reusing a name must never restore old grants.

## Implementation

Use Rust, iroh, Tokio, clap and system Git. Install one executable as `git-peer` and `git-remote-git+iroh`. Run one foreground service for all registered repositories. Reuse its endpoint for outgoing requests when running. Fetch must also work without starting a public service.

Bridge Git’s remote helper connect operation to `git upload-pack` over an authenticated iroh stream. Default to read-only access. Negotiate the first push from an explicit host grant. Remember its destination per remote and require confirmation for changes. Keep submissions under the sender’s reserved remote-tracking prefix and hide them from project fetches. Allow senders to fetch their own submissions. Direct writes require a verified bare repository without worktrees. Let Git enforce the host’s receive policy and run its hooks. Configure peer remotes to fetch heads into `refs/remotes/<label>/*` with automatic tags disabled. Leave integration to Git.

## Acceptance test

Serve app and tools simultaneously. Bob sees and fetches only app. Grant tools, verify both, then revoke app without restarting. Verify login startup, stop, restart and uninstall preserve identity and grants. Test native clone, direct URLs, discovery, removal and rejected pushes. Fetch divergent commits with a dirty checkout and verify local branches, tags, index and working files stay unchanged.

## Later · local CI

Use a separate protocol on the same endpoint. A trusted local shell script decides when to run and invokes existing tools in a disposable detached worktree. Record commit, exit status and log. Expose read-only results first. Keep execution opt-in. A worktree provides no sandbox.
