# Remote access surface audit

Audit date: 2026-12-01  
Audited commit: `de99bc50a255567e6ad107e4ab1ea3df1a835b4d`  
Scope: remote control, worktree placement, provider/file seams, Git, and the
reference capability list in THE-41/THE-98.  
Accountable owner: remote-access maintainers (Blake Ashley).  
Method: inspect accepted OpenSpec, implementation, focused tests, help pages,
and `docs/PORTFOLIO.md`; historical source wording for the prior ten findings
was unavailable, so F01–F10 are explicitly reconstructed from the four child
decisions and the current surface inventory.  
Refresh: after a transport/authentication, provider, placement, remote Git,
control API, or release-channel behavior change, and before declaring THE-41
complete.

This is a bounded repository audit, not a claim of reference-product parity.
Linear owns issue state and accepted follow-up ownership. The child decisions
are THE-98 (this audit), THE-99 (remote enqueue), THE-100 (Unix peer identity),
and THE-101 (transport confidentiality).

## Architecture and surface inventory

| ID / layer | Owner; stability; authentication/confidentiality | Extension; support; failure; test evidence; docs, diagnostics/status, gap |
| --- | --- | --- |
| S01 Interactive transport | `thegn-host` remote terminal/session adapters; SSH/Mosh and Sprites/Vercel stable, Kubernetes/additional providers dev-gated; SSH/provider credentials and transport encryption are owned by those adapters | SSH/Mosh and provider placement adapters; support varies by release channel; launch errors surface to caller; tests in remote terminal/provider suites (no single cross-provider conformance test); [provider recipe](extending/remote-provider.md), `crates/thegn-host/src/remote_term.rs`; provider/connection status is partial; no RDP/VNC transport. |
| S02 Non-interactive control | `thegn-svc::control::ControlApi`; stable; bearer scope on TCP, plaintext backend | HTTP/WS/SSE and gRPC projections; loopback direct, same-host TLS terminator, or encrypted tunnel; invalid topology rejects startup/config; `declared_secure_topology_must_be_complete_and_non_contradictory`, `tls_termination_requires_loopback_boundary_and_advertises_secure_schemes`, `serve_transport_validates_strict_termination_boundary`; [control API](superpowers/specs/control-api.md), [transport decision](superpowers/specs/control-transport-security.md); doctor reports exposure; native TLS is unsupported. |
| S03 Local IPC | `thegn-svc::ipc`; stable; Unix implicit admin requires verified same-effective-UID, named pipe uses platform ACL/client identity | Unix socket and Windows named-pipe implementations; owner-only paths/ACL; missing or mismatched identity denies; `server_peer_identity_requires_same_uid`, `unix_connect_rejects_symlinked_and_shared_parents_before_connecting`; `crates/thegn-svc/src/ipc.rs`, `openspec/specs/control-plane/spec.md`; no unresolved Unix identity gap identified. |
| S04 Data and file projection | Attach stream and provider file interfaces; stable where the owning control/provider is stable; scoped API or provider credentials, transport follows provider | Pane attach stream and `ProviderFiles`; pane snapshot/delta bytes are not generic event-feed payloads; bounded file failure is explicit; provider file tests in `crates/thegn-svc/src/provider.rs`; `docs/remote-document-capabilities.md`; UI status follows attach/provider state; no general remote mount or object-store API. |
| S05 Git/forge reads and writes | `thegn_core::remote::GitLoc`, Git and forge adapters; stability follows adapter; Git/forge credentials remain in their owning host/provider boundary | `GitLoc` local/SSH/provider dispatch; supported host/provider operations only; unsupported operations return errors; remote location tests in `crates/thegn-host/src/agent_tests.rs` and `crates/thegn-core/src/remote.rs`; `openspec/specs/git-backend/spec.md`; diagnostics are operation errors; no path-local fallback is allowed for known remote locations. |
| S06 Provider lifecycle, egress, checkpoints, files | `RemoteProvider`, `ProviderEgress`, `ProviderCheckpoints`, `ProviderFiles` in `thegn-svc`; Sprites/Vercel are stable, other providers are channel-gated | Object-safe provider capability traits; provider credentials/config stay provider-owned; absent capability/API failures are explicit; provider conformance tests in `crates/thegn-svc/src/provider_conformance.rs`; [provider recipe](extending/remote-provider.md); provider health is surfaced where probes exist; no generic SDK or object-store commitment. |
| S07 Reverse tunnels / Iroh | SSH/tunnel control boundary; direct Iroh dev-only; tunnel identity/encryption belongs to operator's SSH/equivalent | No tunnel lifecycle plugin seam is claimed; external tunnel unreachable means control is unavailable; transport config tests in `crates/thegn-core/src/config_daemon.rs`; transport decision and known limitations docs; Thegn does not report external tunnel health; generic tunnel management is not shipped. |
| S08 Merge queue | `thegn-host` merge queue; route/push modes documented; worktree-bound `merge_add` bearer over secure topology | Host control API and registered remote metadata; SSH/provider sources plus origin push; missing endpoint/auth/source or moved branch fails/holds, no local-row fallback; `route_to_host_client_enqueues_but_holds_unverified_provider_source`, `route_to_host_enqueues_registered_metadata_but_holds_unverified_provider_source`; `docs/help/merge-queue.md`, merge-queue spec; doctor does not certify provider source provenance; unverifiable provider source stays held. |
| S09 Control API | `thegn-svc` route registry/capability catalog; stable for declared routes; bearer scopes on TCP, same-user implicit admin only on verified IPC | HTTP, WS/SSE, gRPC, CLI, MCP, plugin allowlists; request denial precedes action; route/scope tests in `crates/thegn-svc/src/control/tests.rs`; control API spec; doctor reports serving exposure; projections are intentionally not feature-equivalent. |
| S10 MCP/plugin projection | `thegn-svc` plugin runtime/control API allowlists; stable only for declared projection; declared scopes and plugin trust model | Capability catalog is extension seam; unsupported call fails as unsupported/unauthorized; catalog and surface-gap tests in `crates/thegn-svc/src/control/`; `docs/api/surface-gaps.md`, plugin API spec; catalog/status exposes gaps; no arbitrary control/UI access. |
| S11 Credentials | Pairing/token store, provider secret delivery, SSH per-worktree owner-only files; stable along owning feature; bearer/pairing and provider credentials | Pairing and provider credential seams; hashes at rest, one-use pairing, scoped/revocable enqueue token; expiry/binding failures rotate or refuse; control pairing tests and merge-queue credential tests; control API and merge-queue docs; doctor avoids secret values; no secret in argv/log/transcript/artifact. |
| S12 Config and release trust | `thegn-core` config validation/trust provenance and host release gates; stable plus dev-only features; repository overlays cannot grant global serve unsafe override | Typed validated config and feature gates; invalid topology/config refuses; `declared_secure_topology_must_be_complete_and_non_contradictory`, `clamp_to_channel_neutralises_experimental_in_stable`, `stable_clamp_keeps_sprites_and_vercel_envs_but_not_other_providers`; release-channel/known-limitations docs; validation/doctor reports exposure; channel matrix must track future feature changes. |
| S13 UI/status | TUI panel, doctor, environment status; channel follows backing feature; owner-scoped local UI and control scopes | Host panel/status adapters; provider or connection errors shown where implemented; environment/provider status tests in host crate; `crates/thegn-host/src/panel/`, `crates/thegn-host/src/cmd/doctor_remote.rs`, known-limitations docs; status is partial across transports; no uniform remote connection dashboard. |
| S14 Recording | Session record routes and audit/event storage; declared session APIs stable; access follows session/control scopes | Asciicast record API; recording start/stop/query errors surface through API; recording route coverage in `crates/thegn-svc/src/control/tests.rs`; control API spec; status is exposed by session record routes; no public sharing, centralized retention, or replay product parity. |
| S15 Diagnostics | `thegn doctor`, config validation, provider/remote health; stable for supported diagnostics; no additional credential beyond local invocation/control scope | Provider probes and topology classifier; unavailable probes are reported as unknown/failure, not healthy; config topology tests and provider conformance tests above; doctor/daemon help docs; output surfaces exposure/health; external tunnel health is outside Thegn's authority. |

## Reconstructed findings

These ten rows account for the prior ten-finding reference. They are
reconstructions, not recovered quotations. Status uses the THE-98 vocabulary.

| ID | Disposition and evidence | Rationale / owner / tracking |
| --- | --- | --- |
| F01 | **resolved** — `docs/superpowers/specs/control-transport-security.md`; `declared_secure_topology_must_be_complete_and_non_contradictory` in `crates/thegn-core/src/config_daemon.rs` | TLS is external, same-host termination or tunnel is supported, and remote backend remains loopback. Owner: THE-101. |
| F02 | **resolved** — `crates/thegn-svc/src/ipc.rs`; `server_peer_identity_requires_same_uid` | Unix implicit local admin checks peer UID and fails closed. Owner: THE-100. |
| F03 | **mitigated** — `openspec/specs/merge-queue/spec.md`; route-to-host tests listed at S08 | True remote enqueue is host-owned and token-scoped. A provider source the host cannot verify still holds for review; this is a bounded residual, not an unsafe fallback. Owner: THE-99; follow-up needs an accepted issue before claiming universal automatic drain. |
| F04 | **resolved** — `crates/thegn-core/src/remote.rs`; `GitLoc`-using callers in `crates/thegn-host/src/` | Remote Git operations use host-aware location metadata instead of assuming every path is local. |
| F05 | **resolved** — `docs/help/merge-queue.md`; `openspec/specs/merge-queue/spec.md` | Return credentials are per-worktree, least-privilege, revocable, and not placed in SSH argv/logs. |
| F06 | **resolved** — `crates/thegn-svc/src/provider.rs`; [provider recipe](extending/remote-provider.md) | Provider lifecycle, egress, checkpoint, and file seams exist without forcing vendor SDKs into core. |
| F07 | **mitigated** — `docs/help/release-channels.md`; `crates/thegn-core/src/channel.rs` | Experimental remote/provider surfaces are clamped on stable. Each release must keep the channel matrix current. |
| F08 | **accepted_risk** — `docs/superpowers/specs/control-api.md`; `docs/api/surface-gaps.md` | Control API projections are intentionally not feature-equivalent. There is no first-party companion application commitment. Owner: API maintainers; revisit on an accepted client product. |
| F09 | **outstanding** — this audit and `openspec/changes/audit-remote-surface-map/` | Previously absent durable surface map/parity decision; this slice supplies the repository artifact. THE-98 still needs tracker linkage and strict OpenSpec validation before closure. |
| F10 | **duplicate** — THE-32 Done; THE-21 and THE-62 own automation and notification rows | Submodule, automation, and notification parity must remain linked to their existing work, not duplicated in THE-41. |

## Product decisions

Statuses describe current Thegn behavior, not the reference product's claims.
Candidate/non-goal rationale includes a revisit trigger.

| Capability | Decision | Rationale / revisit trigger |
| --- | --- | --- |
| SSH / Mosh remote workspaces | **Shipped** | Supported interactive transport; retain its existing implementation. |
| Managed host/container placement and fleets | **Partial** | Provider-specific lifecycle/visibility exists; platform and stable-channel support varies. Revisit each provider against live lifecycle evidence. |
| SFTP / file management | **Partial** | Provider file transfer and document projections exist, not a general SFTP client or mounted remote filesystem. Revisit for a concrete file-management workflow. |
| Tunnels | **Partial** | SSH/encrypted tunnel topology is supported as an operator-owned boundary; no generic tunnel manager. Revisit if users need managed tunnel lifecycle. |
| CLI | **Shipped** | Core control and remote operations are available through CLI; it is not a standalone remote desktop client. |
| Localization | **Shipped** | Localization surface exists; parity of every remote projection remains governed by its own work. |
| Alerts | **Partial** | Notifications and health surfaces exist, but no full remote fleet alerting product. THE-62 owns integration rows. |
| Recording | **Partial** | Session history/audit exists; full remote recording/export/replay parity is not promised. Revisit on retention/export requirements. |
| Desktop sync | **Partial** | Selected provider file synchronization exists; no general desktop sync service. Revisit for a named cross-device workflow. |
| RDP / VNC / Telnet | **Candidate** | No current transport demand justifies another interactive stack. Revisit with an accepted user case, security model, and owner. |
| IAM / RBAC | **Candidate** | Scoped bearer tokens and same-UID local admin cover current single-owner use; multi-user identity is a separate product decision. Revisit for a supported multi-user deployment. |
| Public session sharing | **Non-goal** | Sharing creates identity, consent, abuse, and exposure obligations outside the current owner-operated model. Revisit only with product/security ownership. |
| Serial access | **Non-goal** | No current workspace workflow requires serial transport. Revisit with a named supported device/use case. |
| Tailnet-native discovery | **Candidate** | An encrypted operator tunnel is sufficient for the current contract; discovery adds platform coupling. Revisit if manual endpoint/tunnel setup is a demonstrated blocker. |
| Proxmox | **Candidate** | Provider seam permits a future adapter; no accepted demand/maintenance owner exists. Revisit with lifecycle and live-test commitment. |
| Cloud SDK expansion | **Non-goal** | Add SDKs only for an accepted provider capability; avoid speculative dependency growth. Revisit with an owned provider issue. |
| Generic object storage | **Non-goal** | No generic object-store abstraction is required by current file/provider seams. Revisit when an accepted workflow requires durable object storage. |

## Child reconciliation and follow-ups

| Child | Outcome in this audit | Durable evidence / remaining work |
| --- | --- | --- |
| THE-101 | Accepted and implemented: external TLS termination or encrypted tunnel; loopback plaintext backend; explicit unsafe escape hatch | `docs/superpowers/specs/control-transport-security.md`, `openspec/changes/archive/2026-09-09-secure-remote-control-transport/`; retain topology regression tests. |
| THE-100 | Accepted and implemented: same-effective-UID verification before Unix implicit admin | `crates/thegn-svc/src/ipc.rs`, `openspec/changes/archive/2026-09-09-enforce-unix-control-peer-identity/`; retain peer and socket-path tests. |
| THE-99 | Accepted and implemented for registered worktrees: secure endpoint, scoped return credential, host-owned enqueue, remote-tip ingest, and push alternative | `docs/help/merge-queue.md`, `openspec/changes/archive/2026-09-10-add-remote-enqueue-modes/`; residual: host-unverifiable provider source stays held. Follow-up must define verifiable provenance and automatic-drain acceptance before changing this behavior. |
| THE-98 | Partial: this document records inventory, reconstructed findings, and product decisions | Still link this artifact from THE-98/THE-41 in Linear, create only accepted bounded follow-up issues with owner/priority/criteria, and run strict OpenSpec validation before archive. |

The repository already links THE-41 to children THE-98–THE-101 in
`docs/PORTFOLIO.md`. Do not close THE-41 until THE-98's tracker reconciliation
is recorded and the parent receives its final four-child reconciliation.
