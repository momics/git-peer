# Working with teammates

Run `git peer` in a terminal to see the next step. Use `git peer status` on the computer that hosts a project to check which registrations are usable and who has access. A responsive listener does not prove that another computer can reach it.

## Read and review

Alice hosts a project named `app`. Bob sends Alice the link from `git peer id`. Alice verifies the full key with Bob before granting access.

```sh
git peer repo add . --as app
git peer admit '<bob-identity-url>' app --as bob
git peer repo list
git peer serve
```

Bob can clone the app link directly. From an existing checkout, he can instead attach Alice as a remote.

```sh
git peer add '<alice-app-url>' --as alice
git fetch alice
git log --oneline main..alice/main
```

Both sides keep their own branches. With a clean main branch, Bob can integrate a fast-forward with `git merge --ff-only alice/main`. A saved contact alone grants no access.

## Submit one branch

Read access is the default. If Alice wants submissions from Bob, she runs this on her machine.

```sh
git peer admit bob app --push
```

Bob uses the same remote he fetches from. He can submit one branch at a time, creating it or advancing it by fast-forward.

```sh
git push alice topic
```

Alice can review the result immediately, even after Bob goes offline.

```sh
git log --oneline main..bob/topic
git diff main...bob/topic
```

Her local branches, index and working files stay in place. Bob’s `alice/topic` still tracks Alice’s published branch. A submission does not publish that branch.

Avoid `-u` for submissions. Git sets the upstream to the host’s project branch, which can differ from the submission. Check `git config --get push.autoSetupRemote` if Git sets an upstream automatically.

Submission refs are hidden from ordinary project fetches. Bob can read his own submitted tip into `FETCH_HEAD` without creating another remote. Use the repository URL without a name query, followed by `?inbox=1`.

```sh
git fetch 'git+iroh://<alice-key>/app?inbox=1' refs/remotes/bob/topic
git show FETCH_HEAD
```

Use a separate repository for confidential work. Hiding refs does not isolate a shared Git object store.

## Publish to a bare server

For trusted devices writing directly to a server, register a bare repository with no attached worktrees. Save and verify the laptop’s identity, then run these commands on the server.

```sh
git init --bare --initial-branch=main app.git
git peer repo add app.git --as app
git peer admit laptop app --write
git peer serve
```

On the laptop, use the app link printed by `git peer repo url app` on the server. In an existing checkout with a local `main` branch and no `origin`, run the following.

```sh
git remote add origin '<server-app-url>'
git push -u origin main
```

This updates the server’s actual `main`. From then on, use `git push` and `git pull`. On a second authorized machine, `git clone '<server-app-url>'` sets up the remote and upstream for you.

Direct writes allow ordinary Git operations including tags, multiple branches, deletions and forced updates. The server runs its own Git hooks. Keep hooks under the server operator’s control. Grant this level only to trusted writers. To reject deletions and non-fast-forward branch updates, configure Git on the server.

```sh
git -C app.git config receive.denyDeletes true
git -C app.git config receive.denyNonFastForwards true
```

Git’s `receive.maxInputSize` controls the incoming pack size on the bare server. Set a filesystem quota if you need to bound total storage. The submission limits apply only to inbox pushes.

Git Peer reserves `refs/remotes/*` for submissions and tracking. Direct pushes cannot change those refs. Ordinary receive hooks run on the server. Custom `proc-receive` handlers can redirect a push, so refs delegated to them are unsupported. Use a standard `pre-receive` or `update` hook for policy checks.

## Confirm a changed destination

On the first push to a named remote, the host’s grant selects the destination. This happens before Git sends updates, so even a dry run can establish the destination. Git Peer remembers the key, repository and mode in local Git configuration. To require a particular mode even on the first push, set it explicitly.

If the host switches between submissions and direct writes, the next push stops before sending updates. Check the URL and confirm the change with the host. For example, to accept direct writes to `origin`, run the following.

```sh
git remote get-url --push origin
git peer push-mode origin --write
git push
```

Use `git peer push-mode origin --push` for submissions. Neither command grants access on the host.

## Change access

On the host, `git peer admit bob app --read` returns Bob to read-only access. `git peer revoke bob app` withdraws all access. Existing commits remain in place. If the host changes the destination between submissions and direct writes, confirm the new mode on the sender before retrying.

## Scripts

Redirected lists and status retain their line-oriented formats. Use `--plain` to request that output in a terminal. `--quiet` suppresses confirmations, and `--verbose` adds diagnostic detail on stderr.

## See who tried to connect

On the host, run `git peer activity`. Each device gets one row, newest first. Check the last attempt, connection count and latest result. A saved name comes from your local contacts.

- **Admitted** means the device passed the initial connection check. It says nothing about which repository it accessed or whether it fetched anything.
- **Denied** means the authenticated key had no current grant. This might be a teammate you recognize. It is not a request for access to a specific project.
- **Unavailable** means the host could not check access.

To investigate a recognizable attempt, run these commands with the ID from the listing.

```sh
git peer activity --denied
git peer activity show <id>
```

Verify the full key with the device owner through a separate channel. To grant read access to a project you choose, run `git peer admit --event <id> app --as bob` and confirm the key interactively. Add `--push` only if you want to accept submissions. If the device already has access to a project, use its saved name to manage grants instead.

## Check what changed

`git peer activity --push` lists the 20 most recent push receipts. Use `git peer activity --push --json` for all retained receipts. Use `git peer activity show <id>` to inspect a receipt. A failed attempt has no receipt. For a partially accepted push, only accepted refs appear. Large receipts count omitted updates. Direct writes use Git’s post-receive names, which can include a symbolic alias. Git remains the source of truth for current refs.

`git peer activity clear` forgets recent connections. It preserves push receipts, contacts, grants, submissions and Git data. The list keeps the 256 most recently seen devices. Entries expire after seven days without a connection attempt. The count covers attempts since the entry was created, including changes in access. Receipts expire independently after 30 days or 5 MiB.

## Share and troubleshoot

Run `git peer share` from a registered checkout to see its link, readers and listener state. To get just the URL, run `git peer repo url app`. Add `--copy` to either command or to `git peer id` to copy the link. Treat a suggested name as a convenience. Verify the key separately.

Run `git peer doctor` for local checks. Use `git peer doctor alice` to explicitly try discovery on Alice’s device. A failed connection alone cannot distinguish a device that is offline from a device that refuses access.

### Structured output

Use `--json` with these commands. Most return a single object. Activity prints one JSON object per line. Ignore unknown fields when reading newer versions.

| Command | Fields |
| --- | --- |
| `list` | `peers` with label and key, plus `grants` with repository, key, permission and destination |
| `repo list` | `repositories` with name, path, readers, state and nullable URL |
| `repos alice` | `peer`, `key` and visible `repositories` with name and URL |
| `share` | `name`, `path`, `readers`, `state`, `url` |
| `status` | `state`, `ready`, `managed`, `autostart`, `identity`, `public_key`, `repositories`, `peers` |
| `activity` | `id`, `time` (Unix seconds), `peer` (full key), `status`, `count` |
| `activity --push` | `operation`, `time`, `repository`, `registration`, `peer`, `mode`, `updates`, optional `omitted_updates` |

Keep this output private. It can contain full identities and local paths.

### Shell completions

Generate completions with `git peer completions bash`, `git peer completions zsh` or `git peer completions fish`. For example, load them in the current Bash session with `source <(git peer completions bash)`.
