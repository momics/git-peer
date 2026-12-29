# git peer

Fetch from teammates directly over iroh. Each peer serves their own repositories. Git handles history, review and integration.

[Install and run](docs/installation.md) · [Design decisions](docs/decisions.md) · [Implementation brief](BRIEF.md) · [Verification](docs/verification.md)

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

Inside his existing checkout, Bob chooses a local name for Alice.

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

```sh
git peer list
git peer revoke bob app
git peer repo remove app
```

Removing a registration preserves the checkout. To forget a Git remote in a checkout, use `git remote remove alice`. Adding a remote never grants reciprocal access.

## Local files

Use `git peer config path` to locate the [TOML configuration](BRIEF.md#configuration) and `git peer config edit` to edit it. Set `identity.name` to suggest a name in shared links. The default paths follow XDG conventions on macOS and Linux.

| File | Purpose |
| --- | --- |
| `~/.config/git-peer/config.toml` | Peer labels, registered paths and public keys granted read access |
| `~/.local/share/git-peer/identity.key` | Private endpoint key, owner-only. Never share this file. |
