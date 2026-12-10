# Design: Sandbox backend model and module boundary

This change records the WS02 W2 contract before implementation. The refactor preserves current golden-recorded output. The model and module names below follow `plan/v2/WS02-sandbox-seam.md` §§3.1, 3.2 and 3.10.

## 1. Model: enum plus data profiles (WS02 §3.1, B21)

`Backend` remains a `Copy` enum for built-ins and gains `Named(NamedRef)`. `NamedRef` is a `Copy` handle to a `&'static NamedBackend` from a content-addressed interner. A distinct definition (name plus SHA-256 of canonical JSON) is allocated once and retained for the process lifetime. `const fn Backend::profile()` continues to return `&'static BackendProfile`; after P2, the profile table is the only match on backend variants and remains exhaustive.

B21 assigns code-computed argv to a `Backend` variant and vendor-CLI argv to `Backend::Named` for config-defined, shipped, and plugin backends. Only WS02 changes the shape of `Backend` and `BackendFamily`. A trait is not introduced: dispatch is by family, and argv construction remains pure data.

## 2. Types and fixed columns (WS02 §3.2, B22)

`BackendProfile` contains `label`, `binary`, `family`, `rootful`, `oci: Option<&OciDialect>`, `manifest: &EnforcementManifest`, `liveness`, `start`, `probe: ProbeKind`, and `doctor_note`. The optional OCI dialect is present for OCI-family profiles. Start recipes remain data.

`OciDialect` captures OCI differences as data: dialect kind; user mapping; GPU flag; proc hardening; integer CPU support; labels-on-create; runtime and connection flags; privilege and outer prefixes; process-list format; GC-list command; image-exists, pull, and inspect commands; post-create checks; disk usage; volume-owner labels; mount remedy; and event shape. This includes quirks such as Apple's integer CPU limits and Podman's keep-id mapping.

`BackendFamily` contains `Oci`, `Bwrap`, `Systemd`, `Confined`, `Seatbelt`, `WinHelper`, `Host`, and `Template`, plus transitional `WinAppContainer` and `WinJobObject` rows until their separately owned removals/migration.

`EnforcementManifest` has no `Default`; built-in rows must declare every column, and config-defined rows must define them. Its fixed B22 columns are:

- Enforcement and isolation: `class: ClassRule`, `fs: FsIsolation` (including `AccessControlled`), `home: HomeSealing` (`TmpfsSlot`, `NotVisible`, `DenyRules`, or `Unsupported`), `net: NetSupport`, `egress: EgressSupport`, `protected_state: ProtectedState`, `remap`, `projection`, `single_file_mounts`, `kill_tree`, `pty`, `resident`, and `lifecycle: LifecycleCaps`.
- Evidence and controls: `applies_thegn_confine`, `nested_userns`, `nested_sandbox_kernel`, `ceilings`, `hardening` (integrity and availability lists), `secrets`, `events`, `notes`, and `verification` (`Verified`, `Unverified(&str)`, `Declared`, or `Attested { at }`).
- WS02 refactor columns: `scoping`, `slots`, `runs_on`, `placement`, `host_scope_wrap`, `private_tmp`, and `gc`, which replace current per-family predicates and support deriving the matrix and argv gates.

Host-dependent state is an overlay, never a manifest column. Examples include `ConfineReport`, `SeatbeltProbe`, and `WinProbeReport`; producers overlay them into effective truth. A `Probed` class remains `HostProcess` until an applicable report supplies evidence. `HomeView::Denied` and `HomeSealing::DenyRules` satisfy the sealed-home contract (B23).

## 3. Module split (WS02 §3.10)

The flat sibling modules are `sandbox_run`, `sandbox_kind`, `sandbox_spec`, `sandbox_refusal`, `sandbox_admit`, `sandbox_hostname`, `sandbox_resolve`, `sandbox_git_mounts`, `sandbox_containers`, `sandbox_oci_lifecycle`, `sandbox_teardown`, `sandbox_enter`, `sandbox_argv_bwrap`, `sandbox_argv_systemd`, `sandbox_secret_env`, `sandbox_oci_argv`, and `sandbox_gc`. `sandbox.rs` becomes a facade under 250 lines, re-exporting every public path and crate-visible items needed by existing callers and tests. The sibling naming is fixed by B7.

## 4. Freeze window and pre-freeze obligations (B7)

Before the golden suite is recorded, all changes that affect golden-recorded output must merge in W0/W1: WS00-P1-02 through P1-05; WS01-P1-02, P1-03, P1-04, P1-06, P3-01, P3-02, P6-01, and P6-02; WS03-P3-01; WS04-P1-04; WS05-P0-03; WS06-P0-01 and P0-02; WS07-P0-01 and P0-02; and WS11-P3-01 and P3-02. WS05-P0-02 and P0-04 land in W1 only with their evidence; otherwise they land in W3 and regenerate only the affected Apple shards. WS02-P1-02b depends on the W1 gate.

The window opens when WS02-P1-02b merges and closes when WS02-P2-08 merges. From the opening through the close, no lane outside WS02 edits `crates/thegn-core/src/sandbox*.rs`, `capabilities.rs`, `sandbox_matrix.rs`, `sandbox_backend.rs`, `sandbox_truth.rs`, or `sandbox_support.rs`; no outside lane creates a new file matching `sandbox*.rs` in that interval. Only WS02 freeze lanes edit the frozen files. A non-WS02 fix that cannot wait lands as an extra commit on the active freeze lane, with its affected golden shard regenerated and the reason in the commit message.

For every non-WS02 lane merged during the window, the mechanical check below must be empty:

```sh
git diff --name-only <base>.. -- 'crates/thegn-core/src/sandbox*.rs'
```

The check is performed against that lane's base. The rule protects the module moves and shared contracts until WS02-P2-08 closes the window.
