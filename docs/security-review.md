# Defensive review · 29 December 2026

A separate AI reviewer inspected the peer admission change and existing controls. The implementation team ran local tests and checked the locked dependencies. This was a source review, not an external certification or a live deployment test.

## Access decisions

The serving endpoint authenticates the connecting key through iroh. The incoming handshake hook requires an active grant to at least one repository. A stored label is insufficient. Outgoing connections remain independent. Discovery and upload-pack reload the configuration and apply repository grants again. An unreadable or malformed policy denies incoming access.

The [handshake test](../tests/handshake.rs) opens no application stream and checks for an explicit connection close. The [loopback suite](../tests/smoke.sh) covers contacts without grants, filtered discovery, denied reads, invalid policy and recovery, loss of the final grant, and outbound fetching through a running listener. The original implementation returned a successful empty listing to an ungranted contact. The updated test expects the connection to fail.

## Trust assumptions and follow-up work

| Boundary | Current behavior | Recommendation |
| --- | --- | --- |
| Local policy | The service reads TOML by path. It trusts the configuration location and its parent directories. | Keep XDG roots private. Consider enforcing owner and write permissions and defining a symlink policy. |
| Repository storage | Registration validates the checkout, but later reads use the current contents of that path and Git’s object store. | Register only trusted paths. Remove registrations before moving or replacing checkouts. Use separate repositories for material with different readers. Review linked worktrees and shared object stores before sharing. |
| Installation | A checksum detects damaged archives. The installer and checksum share a publisher with the binary. | Inspect the installer or build from a reviewed revision. Consider signed release attestations. |
| Service environment | The service uses the registered executable search path and the host’s Git configuration. | Register with a trusted PATH. Consider pinning the Git executable and documenting a narrower child environment. |
| Availability | The 64 inbound slots cover handshakes and transfers. There is no per-key budget or equivalent cap on same-user local forwarding. | Consider separate handshake and transfer budgets and per-key limits for larger teams. |
| Network privacy | Handshake admission precedes application traffic. Address discovery and handshake work can occur earlier. | Do not assume address anonymity or network-level filtering. Revoking a grant cannot recall previous copies or stop a transfer already authorized. |

## Dependency check

`cargo audit` against RustSec database commit `a55cc7fefab101e5223852f9110e3f61692a139b` reported zero known vulnerabilities and one maintenance warning, [RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543.html) for chrono 0.4.46. The locked dependency is Windows-specific through netwatch. `cargo tree --locked --target <target> -i chrono` showed no dependency path for either CPU architecture on Linux or macOS. Recheck before adding Windows support.
