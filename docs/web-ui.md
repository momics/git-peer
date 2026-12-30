# Git Peer in the browser

The local UI is included in default source builds and standard releases starting with v0.2.0. Open a browser session from your terminal.

```sh
git peer ui
```

To try it from this checkout, [build and install from source](installation.md#build-from-source). Use `git peer ui --no-open` to open the printed link yourself on this computer. Native Git transfers also need the matching `git-remote-git+iroh` helper on PATH. The installer sets up both commands.

Keep the terminal open. The browser UI and repository sharing start independently. Stopping sharing leaves the UI available. Press Ctrl-C in the terminal to close the UI server. The session expires after 30 minutes of inactivity. If you reload or close the tab, start a fresh session. Treat the launch link as private.

## First exchange

1. On the host, register a local repository. Check the name and the full path. The repository starts with no readers.
2. On the other computer, copy the public identity link. Verify the full key with its owner before saving the peer and granting access on the host.
3. Start sharing on the host. On the other computer, discover the repositories shared by that peer. Clone in a terminal or connect an existing checkout.
4. Fetch and inspect changes. Fetching does not merge them. Use Git to decide what lands on your branch.

A connection record shows the last time a device contacted this endpoint. Admission at the connection level does not mean a repository was read. Only a confirmed Git update produces a push receipt. See [Working with teammates](peer-workflows.md) for submission and direct-write behavior.

## Work on a checkout

Start the UI from a checkout to open it without granting access to anyone. Repositories cloned through the UI are available for the session. To keep them in the list, register them. Registration and granting access are separate steps.

Use **Changes** to review diffs, stage files and commit. **History** shows the current branch’s recent commits. Push the checked-out branch to a named peer remote. A submission leaves the host’s project branches alone. Use **Fetch submitted tip** to inspect your submission in `FETCH_HEAD`. Direct pushes update the bare server. Pull requires an upstream and only fast-forwards. Use the terminal for conflict resolution, merges, history rewrites and non-peer remotes.

Refresh if another tool changes the checkout, staged files or push mode. The UI checks the state you confirmed before applying the operation. Avoid concurrent edits from another Git client during the operation itself. Git takes its own locks after those checks.

## Sessions and updates

The UI listens only on IPv4 loopback on a temporary port. The launch URL carries a single-use secret in its fragment. Open it within two minutes. The page removes that fragment and exchanges the secret for an in-memory session token. Each API request requires that token and the same browser origin. No assets come from a CDN. Local software running as your user remains inside the trust boundary.

The browser uses the same local configuration and Git repositories as the CLI. Keep the tab private. It can display device keys, paths, commit history and changes. Review repository configuration and hooks before operating on a checkout you did not create. A stale configuration requires refreshing and confirming the change again.

Use `git peer upgrade --check` to check published versions and `git peer upgrade` to install a newer standard release. To keep a CLI-only installation, [rebuild from source with default features disabled](installation.md#build-from-source) when updating.

## Command coverage

Each row names a CLI command and its browser route or terminal handoff. Keep this table current when changing the CLI. A browser session never exposes a shell or a general command runner.

| Command | Surface |
| --- | --- |
| `id` | Identity and copyable public link |
| `add` | Add peer or connect a repository |
| `repos` | Shared with me, on demand |
| `list` | Peers and repository access |
| `activity` | Recent connections and confirmed pushes |
| `activity show` | Connection or receipt details |
| `activity clear` | Clear recent connections |
| `admit` | Grant access after checking the key |
| `revoke` | Remove access or downgrade to read |
| `push-mode` | Confirm a changed destination |
| `repo add` | Register a local path |
| `repo pin` | Confirm an existing registration |
| `repo list` | Repositories |
| `repo url` | Copy the repository link |
| `repo remove` | Stop sharing a repository |
| `share` | Repository overview |
| `config path` | Settings |
| `config edit` | Settings, finish in a terminal |
| `serve` | Service menu, foreground command in a terminal |
| `start` | Start sharing |
| `stop` | Stop managed sharing |
| `status` | Service state |
| `install` | Start at login |
| `uninstall` | Disable login startup |
| `doctor` | Diagnostics |
| `completions` | Choose a shell |
| `upgrade` | Check releases, upgrade in a terminal |
| `ui` | Launch from a terminal |
