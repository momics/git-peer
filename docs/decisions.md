# Design decisions

## Git owns history

Each developer owns their checkout. Alice can fetch Bob’s main as `bob/main` even if both have diverged. She can compare, merge, cherry-pick or ignore it. No incoming push can change her branches because the service only runs upload-pack. No branch protection rules or shared default branch are required. A conventional origin can coexist with peer remotes.

This protects against remote writes. A local user can still explicitly run `git pull`, change refspecs or merge. Treat repository access as access to the whole history, including material beyond the branches normally fetched. Keep sensitive work in a separate repository. Revoking access cannot recover copies already fetched.

## One endpoint, many repositories

Use one key per user per machine. This keeps one address and one background process across projects. Separate devices can be revoked independently. Losing the private key requires distributing a new public key and updating grants. Back up the private key securely if continuity matters. Never run two devices with the same key.

The serving user selects a stable repository name. The receiving user selects a local peer label, normally also the Git remote name. An optional URL query suggests a label without requiring an online lookup. Verify the key through a trusted channel. A label is neither evidence of identity nor a grant. A key authenticates a device, not the authorship of commits.

Discovery lists only grants for the requesting key. The server checks authorization again when opening a fetch. Removing a repository clears its grants. Reusing the same name changes what existing remote URLs address, so avoid recycling names for unrelated projects.

## Small integration surface

Rust gives direct access to iroh and Tokio. Git finds the CLI as `git-peer` and dispatches `git+iroh://` URLs to `git-remote-git+iroh`. The two names share one implementation. System Git handles negotiation, packs and local ref updates. This keeps Git upgrades independent and avoids shipping a second implementation of Git.

A relay can carry encrypted traffic when direct connectivity fails. There is no central repository and no offline store. A peer must be serving for a new fetch. User service managers provide login startup without a privileged daemon. The foreground mode also works for occasional sharing.

## Later work

Keep CI separate from repository read access. Start with a trusted local shell script and a disposable detached worktree at the exact commit. The script owns triggers and build commands. Do not execute a peer-supplied script automatically. Even a trusted script can execute untrusted code via build tools. A worktree isolates files, not privileges. Expose read-only results over a separate protocol before considering remote triggers or container isolation.

## Wire protocol

The iroh ALPN is `git-peer/1`. Each connection carries a request on a bidirectional stream. Control frames contain a four-byte big-endian byte count followed by UTF-8 JSON. The Rust enums in [net.rs](../src/net.rs) define the format. The server derives the caller’s public key from the authenticated connection and loads current grants for each request.

- `"Repos"` returns a filtered list of names.
- `{"Fetch":{"repo":"app"}}` returns `"Ready"` on success. Subsequent bytes are the native Git upload-pack conversation. There is no remote command string, client-supplied path or receive-pack operation.
- A missing name and a denied name return the same failure.

A private Unix socket lets local commands reuse the serving endpoint for outgoing requests and check readiness. Without the service a fetch uses a temporary client. The local control interface and the remote protocol accept different request types. Future CI requests belong on their own ALPN with their own permissions.

The listener caps simultaneous inbound requests at 64 and passes a 300-second inactivity timeout to upload-pack. This bounds concurrent peer work without setting a fixed deadline for an active transfer.

## Admission after the handshake

The serving endpoint uses iroh’s `EndpointHooks::after_handshake`. At that point TLS has authenticated the remote key. Incoming connections require at least one current repository grant. An unknown key, a contact with no grants, or a configuration error results in a generic close before the application accepts a stream. Outbound connections remain independent, including requests sent through the running service.

Admission does not authorize a particular repository. A fresh configuration read checks discovery and fetch requests, including grants changed since the handshake. Revocation stops new access but does not interrupt an already authorized transfer.

This boundary cannot prevent handshake work or hide network addresses. Iroh can start NAT traversal before the hook runs. See the [iroh hook contract](https://docs.rs/iroh/1.7.0/iroh/endpoint/trait.EndpointHooks.html#method.after_handshake).
