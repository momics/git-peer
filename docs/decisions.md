# Design decisions

## Git owns history

Each developer owns their checkout. Alice can fetch Bob’s main as `bob/main` even if both have diverged. She can compare, merge, cherry-pick or ignore it. Submissions update only a reserved remote-tracking prefix. Direct writes require a separate grant on a bare repository without worktrees. No branch protection rules or shared default branch are required. A conventional origin can coexist with peer remotes.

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
- `{"Fetch":{"repo":"app"}}` returns `"Ready"` on success. Subsequent bytes are the native Git upload-pack conversation. The host resolves the repository name locally.
- An inbox request exposes only the authenticated submitter’s refs. Project fetches omit submission refs. Both views share objects, so confidentiality requires separate repositories.
- The host selects the push destination from the authenticated key’s grant. Before forwarding Git traffic the client records the destination in local remote configuration. Later requests include the expected mode so a grant change cannot silently turn a submission into a direct write. Git proc-receive reports the actual updated ref so a submission cannot falsely advance the sender’s view of the host branch. See [the workflow](peer-workflows.md) for upstream behavior.
- A missing name and a denied name return the same failure.

Direct pushes use Git’s receive-pack on the verified bare repository. Git handles ref selection, atomicity and repository policy. Temporary hook wrappers recheck authorization, protect the reserved tracking refs and collect confirmed updates from post-receive. They call the operator’s existing hooks without modifying repository files. A custom proc-receive dispatcher could redirect updates outside that transaction, so commands delegated to one fail closed. Configure policy in the bare repository itself. Server Git runs without global and system Git configuration.

A private Unix socket lets local commands reuse the serving endpoint for outgoing requests and check readiness. Without the service a fetch uses a temporary client. The local control interface and the remote protocol accept different request types. Future CI requests belong on their own ALPN with their own permissions.

The listener caps simultaneous inbound requests at 64 and passes a 300-second inactivity timeout to upload-pack. This bounds concurrent peer work without setting a fixed deadline for an active transfer.

## Admission after the handshake

The serving endpoint uses iroh’s `EndpointHooks::after_handshake`. At that point TLS has authenticated the remote key. Incoming connections require at least one current repository grant. An unknown key, a contact with no grants, or a configuration error results in a generic close before the application accepts a stream. Outbound connections remain independent, including requests sent through the running service.

Admission does not authorize a particular repository. A fresh configuration read checks discovery and fetch requests, including grants changed since the handshake. Revocation stops new requests. A fetch already in progress can finish. Push authorization is checked again on the receiving side before accepting updates.

This boundary cannot prevent handshake work or hide network addresses. Iroh can start NAT traversal before the hook runs. See the [iroh hook contract](https://docs.rs/iroh/1.7.0/iroh/endpoint/trait.EndpointHooks.html#method.after_handshake).

## Local activity and receipts

The host needs two answers. Which devices tried to connect, and which Git refs changed? The authenticated handshake answers the first question. Git’s confirmed updates answer the second. Recording every command, failed transfer and intermediate state is unnecessary for either.

The listener keeps one local row per authenticated device key with its latest decision, time and count. The check precedes repository selection, so a connection cannot imply a particular request. A label is resolved locally. A denial ID identifies a particular key and expires when the decision changes. Admission still requires explicit verification of the full key and selection of a project.

A bounded queue lets the listener continue when activity storage is slow. The host reports dropped observations. Keep the 256 most recent devices and expire each row seven days after its last attempt. Push receipts have their own 30-day retention. Each store has a 5 MiB ceiling including staging and rotation. Clearing the device list leaves receipts and Git data alone.

Recording is best effort. A crash or full disk can leave a Git update without a receipt. Reconcile with Git before retrying.

## Local browser session

The default `web-ui` feature embeds the browser assets and uses the existing Tokio runtime. A build with `--no-default-features` contains the CLI and Git helper alone. Browser sessions start explicitly via `git peer ui` and listen on loopback. Both surfaces use Rust operations for permission changes, repository registration and service control. Git remains responsible for creating commits, updating refs and enforcing server policy.

Keep browser access local and temporary. A single-use launch credential becomes an in-memory bearer token. Require the exact host and origin for browser operations and accept only named JSON requests. The browser never receives an editor endpoint or a general-purpose command runner. Mutations use a revision of the public identity and validated configuration so a stale confirmation cannot silently overwrite a CLI change.

Run the browser checks with the default build and verify that the build with default features disabled still works. Update the [command inventory](web-ui.md#command-coverage) when a CLI operation changes.
