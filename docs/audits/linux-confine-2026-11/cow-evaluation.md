# Copy-on-write evaluation for build and cache directories

## Decision

Do not adopt bubblewrap overlay mounts for ignored build directories or cache
stores based on this evaluation. No workload timings or correctness results
were collected, so none of the three adoption gates can be demonstrated. This
is a conservative hold, not a measured finding that overlay is slower or
incorrect. WS03-P2-05 should use private per-worktree directories for stores
that are not verified on use; shared stores should only remain writable after
the verification classification below is validated against the host tool
versions and corrupt-entry experiments. WS03-P8-01 should not proceed on the
basis of this spike. There is no reflink fast path for worktree creation (B49).

The planned adoption gates are: incremental rebuild time no more than 1.3x
native, zero corpus correctness failures, and overlay upper growth no more
than 2x the changed bytes. This work collected no timing, correctness, changed
byte, or upper growth data, so all gates are **not evaluated**.

## Environment and workload status

The issue worktree resides on btrfs (`findmnt -T .` reported btrfs, mounted
read-write with zstd compression). `bwrap --version` reported 0.13.1. The
environment had `mkfs.btrfs`; `mkfs.xfs` and `mkfs.ext4` were not found on the
command path. No XFS or ext4 test volumes were available in the inspected
environment. No loop images were created or mounted.

The lane instructions prohibit running `cargo`, `npm` workload commands,
compilers, or build/test commands on this machine. Consequently, the corpus
was not prepared and none of the requested native, overlay, or reflink runs
were performed. The following matrix records that limitation explicitly.

| Filesystem | Workload | Native | bwrap overlay | Reflink | Correctness |
| --- | --- | --- | --- | --- | --- |
| btrfs | Rust cold / incremental build | Not run | Not run | Not run | Not run |
| btrfs | Node `npm ci` / `npm test` | Not run | Not run | Not run | Not run |
| XFS | Rust cold / incremental build | Not available; not run | Not available; not run | Not available; not run | Not run |
| XFS | Node `npm ci` / `npm test` | Not available; not run | Not available; not run | Not available; not run | Not run |
| ext4 | Rust cold / incremental build | Not available; not run | Not available; not run | Not available; not run | Not run |
| ext4 | Node `npm ci` / `npm test` | Not available; not run | Not available; not run | Not available; not run | Not run |

The overlay hardlink/copy-up, inotify, upper-growth, and cleanup checks were
not run. Cache lower experiments against `~/.cargo/registry/src` and
`~/.cache/pre-commit` were also not run. Thus no reflink timing numbers are
available.

## Current cache mount inventory and classification

The issue description's 16-entry snapshot is stale. At this worktree's source,
`auto_cache_mounts()` in `crates/thegn-core/src/sandbox_mounts.rs` has 13
candidate roots and marks each returned mount read-only. `.cache/prek`,
`.cache/pre-commit`, and `.cache/sccache` are explicitly absent from this
function; the source comment says the host crate gives those caches private
writable copies. The table therefore covers every current `auto_cache_mounts()`
candidate, not the old 16-entry list. Findings are documentation-based; no
corrupt-one-file experiment was run. “Not verified” is the safe classification
when on-use verification is absent, conditional, or unclear.

| Bound path | Store kind | Verified on use by host tool? | Recommended handling for WS03-P2-05 |
| --- | --- | --- | --- |
| `.cargo/registry` | Mixed: index metadata, `.crate` archives, extracted source under `src/` | Partly. Cargo verifies a remote archive when downloading it, but the current Cargo reference says an already-downloaded `.crate` is not rechecked; extracted sources are skipped when already unpacked. | Split by subdirectory: keep index/cache convenience read-only; put `src/` behind a private upper or private per-worktree directory. Do not treat the whole root as content-verified. |
| `.cargo/git` | Git database and extracted checkouts | Not established for subsequent use of cached checkout bytes. No on-use tamper check was confirmed. | Private per-worktree directory for extracted checkouts; keep shared Git object data read-only unless an experiment proves its use-time checks. |
| `.rustup` | Executable toolchains and components | No on-use verification established; install/update integrity checks do not establish revalidation before execution. | Read-only mount, with private per-worktree state for any writes. |
| `.npm` | Mixed: `_cacache` content-addressed data and other npm cache data, including executable cache uses | Partly. npm documents integrity verification on cacache insertion and extraction, but this classification does not cover every entry under the broad `.npm` root. | Split `_cacache` from executable/other entries; share only the verified content-addressed portion read-write after version-specific corruption testing. Keep executable cache private. |
| `.cache/pnpm` | Content-addressed package store | Partly. `verify-store-integrity` defaults true and checks before linking, but can be disabled. | Share read-write only with the setting enforced and validated; otherwise private per-worktree directory. |
| `.cache/yarn` | Package archive cache | Partly. Yarn Berry checks cache checksum against the lockfile by default, but behavior is configurable; version and cache-format coverage is unknown here. | Keep read-only or private per-worktree until the installed Yarn generation and configuration are checked. |
| `go/pkg/mod` | Downloaded module zips and extracted sources | Partly. Go verifies downloaded content against `go.sum` or the checksum database, but tampering with already-cached data is checked separately by `go mod verify`; private module/checksum settings can bypass public checksum verification. | Private per-worktree directory unless host-side verification is explicitly run; do not infer extracted-source revalidation from download verification. |
| `.cache/go-build` | Compiled build outputs | Not established by this research as an integrity check against an independent trusted digest at cache use. | Private per-worktree directory. |
| `.cache/pip` | HTTP response cache and locally built wheels | Partly. pip supports hash-checking mode, but ordinary cache use is not documented as revalidating every cached wheel against a trusted lock hash. | Private per-worktree directory unless installs enforce hashes and the relevant cache path is isolated. |
| `.cache/uv` | Download and build cache | Unclear. The reviewed cache documentation does not establish a general on-use tamper check. | Private per-worktree directory pending a version-specific verification experiment. |
| `.m2/repository` | Downloaded artifacts and metadata | Partly. Maven Resolver supports expected checksums, but this does not establish that every artifact is revalidated from a trusted source on each local-cache use. | Private per-worktree directory unless checksum verification is configured and validated. |
| `.gradle/caches` | Downloaded dependency artifacts and metadata | Partly. Gradle dependency verification checks against project verification metadata when configured; it is not guaranteed by the cache alone. | Private per-worktree directory unless dependency verification is enabled and validated. |
| `.cache/nix` | Nix client cache data (not the immutable `/nix/store`) | Unclear for this root; Nix store-path verification documentation does not establish verification for all data under `.cache/nix`. | Keep read-only as a target-side convenience; do not classify as verified shared writable storage. |

The three private caches excluded from `auto_cache_mounts()` are `.cache/prek`,
`.cache/pre-commit`, and `.cache/sccache`. They are outside the current table's
host-mounted set and the code comment describes them as private writable
copies. Confirm that behavior at the cache-isolation implementation before
changing it.

### Documentation reviewed

- Cargo states that cached downloaded `.crate` archives are not checksum
  validated again and distinguishes archives from extracted sources:
  [Cargo registry data](https://doc.rust-lang.org/stable/nightly-rustc/cargo/sources/registry/trait.RegistryData.html),
  [Cargo Home](https://doc.rust-lang.org/cargo/guide/cargo-home.html).
- Go documents `go.sum` verification for downloaded modules and the separate
  `go mod verify` check for cached archives and extracted directories:
  [Go Modules Reference](https://go.dev/ref/mod).
- npm documents cacache integrity checks on insertion and extraction:
  [npm cache](https://docs.npmjs.com/cli/commands/npm-cache/).
- pnpm documents `verify-store-integrity` (default true) and its shared-store
  trust assumptions:
  [pnpm store settings](https://github.com/pnpm/pnpm/blob/main/pnpm/docs/settings/store.md).
- pip documents its cache and hash-checking behavior:
  [pip caching](https://pip.pypa.io/en/stable/topics/caching/),
  [pip secure installs](https://pip.pypa.io/en/stable/topics/secure-installs/).
- Gradle documents that dependency verification requires configured
  verification metadata:
  [Gradle dependency verification](https://docs.gradle.org/current/userguide/dependency_verification.html),
  [Gradle dependency cache](https://docs.gradle.org/current/userguide/dependency_caching.html).
- Maven Resolver documents checksum support, which does not by itself establish
  on-use validation of every local artifact:
  [Maven Resolver expected checksums](https://maven.apache.org/resolver/expected-checksums.html).
- Yarn documents configurable checksum mismatch behavior:
  [Yarn configuration](https://yarnpkg.com/configuration/yarnrc),
  [Yarn checksum mismatch](https://yarnpkg.com/advanced/error-codes#yn0018---cache_checksum_mismatch).
- Nix's documented verification applies to store paths; it does not answer
  verification behavior for the separate client cache root:
  [Nix store verify](https://releases.nixos.org/nix/nix-2.34.0/manual/command-ref/nix-store/verify.html).

## Commands and remaining evidence

Environment inspection commands: `findmnt -T . -o TARGET,FSTYPE,OPTIONS`,
`bwrap --version`, and command-path checks for `mkfs.btrfs`, `mkfs.xfs`, and
`mkfs.ext4`. The requested cargo/npm workload and filesystem correctness
commands were not run due to the lane's explicit no-build/no-test constraint.
The issue should be resumed on an approved benchmark host to collect the full
matrix, run the overlay correctness checks, inspect installed package-manager
versions/configurations, and perform isolated corruption experiments.
