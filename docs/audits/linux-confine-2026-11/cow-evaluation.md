# Copy-on-write evaluation for build and cache directories

## Decision

Do not adopt bubblewrap overlay mounts for ignored build directories or cache
stores based on this evaluation. No workload timings or correctness results
were collected, so none of the three adoption gates can be demonstrated. This
is a conservative hold, not a measured finding that overlay is slower or
incorrect. WS03-P2-05 should use private per-worktree directories for stores
that are not verified on use; shared stores should remain read-only unless
their actual bytes are authenticated against an independent trusted digest.
WS03-P8-01 should not proceed on the basis of this spike. There is no reflink
fast path for worktree creation (B49).

The planned adoption gates are: incremental rebuild time no more than 1.3x
native, zero corpus correctness failures, and overlay upper growth no more
than 2x the changed bytes. No per-filesystem or overall gate can be applied:
the incremental-time ratio, correctness failures, changed bytes, and upper
growth are all unmeasured. The overall decision therefore remains “do not
adopt” under the plan's rule.

## Environment and workload status

The issue worktree resides on btrfs (`findmnt -T .` reported btrfs, mounted
read-write with zstd compression). `bwrap --version` reported 0.13.1. The
environment had `mkfs.btrfs`; `mkfs.xfs` and `mkfs.ext4` were not found on the
command path. No XFS or ext4 test volumes were available in the inspected
environment. No loop images were created or mounted.

The lane instructions prohibit running `cargo`, `npm` workload commands,
compilers, or build/test commands on this machine. `thegn info` also reported
that stored hosts are unavailable, so no authorized scratch host could be
selected through the configured runner. Consequently, the corpus was not
prepared and none of the requested native, overlay, or reflink runs were
performed. Corpus sizes, benchmark command transcripts, and sample counts are
not available; completed samples: **0** for every variant and workload. Do not
interpret blank timing data as zero time.

The requested benchmark invocations were cold `cargo build`, incremental
`cargo build` after touching one source file, and `npm ci && npm test`, each in
native, bwrap-overlay, and reflink-clone variants. These commands were not run;
there is no recorded corpus or harness from which to claim exact commands,
sizes, or timings. The two cache-lower workloads (`~/.cargo/registry/src` and
`~/.cache/pre-commit`) were also not run.

| Filesystem | Workload                      | Native  | bwrap overlay | Reflink | Samples per variant | Correctness |
| ---------- | ----------------------------- | ------- | ------------- | ------- | ------------------- | ----------- |
| btrfs      | Rust cold / incremental build | Not run | Not run       | Not run | 0 / 0 / 0           | Not run     |
| btrfs      | Node `npm ci` / `npm test`    | Not run | Not run       | Not run | 0 / 0 / 0           | Not run     |
| XFS        | Rust cold / incremental build | Not run | Not run       | Not run | 0 / 0 / 0           | Not run     |
| XFS        | Node `npm ci` / `npm test`    | Not run | Not run       | Not run | 0 / 0 / 0           | Not run     |
| ext4       | Rust cold / incremental build | Not run | Not run       | Not run | 0 / 0 / 0           | Not run     |
| ext4       | Node `npm ci` / `npm test`    | Not run | Not run       | Not run | 0 / 0 / 0           | Not run     |

XFS and ext4 blockers: `mkfs.xfs` and `mkfs.ext4` were not found on the
inspected command path, and no volumes were available. Loop-mounted images
were not attempted; whether they are feasible here is **not verified**. The
lane's prohibition on build/workload commands independently prevents collecting
the matrix even on the available btrfs filesystem. No filesystem-specific
timing or correctness conclusions can be drawn.

The overlay hardlink/copy-up, inotify, upper-growth, and cleanup checks were
not run. Cargo hardlink behavior: not measured. Inotify events: not measured.
Upper growth and changed-byte counts: not measured, so the 2x threshold is not
evaluated. Cleanup of uppers and work directories: not checked. Cache lower
experiments against `~/.cargo/registry/src` and `~/.cache/pre-commit` were not
run. Thus no native, overlay, or reflink timings are available, including for
the additional cache workloads.

## Current cache mount inventory and classification

At this worktree's source, `auto_cache_mounts()` in
`crates/thegn-core/src/sandbox_mounts.rs` has 13 candidate roots and marks each
returned mount read-only. The original inventory has 16 paths when the three
private caches omitted from that helper are included. `build_cache.rs` creates
sandbox-private writable copies for `.cache/prek` and `.cache/pre-commit`, and
isolates the sandbox sccache data directory when the sccache policy activates.
Installed tool versions, effective settings, and isolated corrupt-entry checks
were not collected. Findings below are documentation/source review only;
unless an independent trusted digest is checked against the bytes actually
used, classify the store as **not verified on use** and keep it read-only or
private.

| Bound path                                | Store kind                                                            | On-use verification and installed settings                                                                                                                                                                                                                                                                                                               | Safe handling for WS03-P2-05                                                                                                                                                                                          |
| ----------------------------------------- | --------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `.cargo/registry`                         | Index metadata, `.crate` archives, and extracted sources under `src/` | **Not verified on use** as a whole. Cargo download-time checks do not revalidate already cached archives or extracted sources. Installed Cargo version and settings: not collected; corrupt-entry check: not run.                                                                                                                                        | Split paths. Keep convenience/index data read-only. Keep `src/` private per-worktree.                                                                                                                                 |
| `.cargo/git`                              | Git object data and extracted checkouts                               | **Not verified on use** for cached checkout bytes. Installed Cargo version/settings and corrupt-entry check: not collected.                                                                                                                                                                                                                              | Private per-worktree for checkouts; shared Git data read-only.                                                                                                                                                        |
| `.rustup`                                 | Executable toolchains and components                                  | **Not verified on use** before execution. Installed rustup settings/version and corrupt-entry check: not collected.                                                                                                                                                                                                                                      | Read-only; private per-worktree for any sandbox writes.                                                                                                                                                               |
| `.npm/_cacache` within `.npm`             | HTTP and package response cache                                       | **Not verified on use** against an independent expected digest for all reads. npm's integrity metadata establishes consistency with data inserted into the same cache; that alone does not authenticate cache metadata or bytes against a trusted lockfile. Installed npm version/settings and corrupt-entry check: not collected.                       | Read-only or private. Share writable only for specific reads where returned bytes are checked against an independent trusted digest (for example lockfile integrity) before use, after a version-specific experiment. |
| Other `.npm` entries                      | Mixed cache data, including executable cache uses                     | **Not verified on use**. Installed npm version/settings and isolated check: not collected.                                                                                                                                                                                                                                                               | Private per-worktree; the broad root stays read-only.                                                                                                                                                                 |
| `.cache/pnpm`                             | Content-addressed package store                                       | **Not verified on use** against an independent trusted digest. `verifyStoreIntegrity` verifies bytes against hashes in the store's own index. pnpm documents that the store assumes mutually trusted writers and the setting does not protect a store writable by untrusted processes. Version/settings and isolated corrupt-entry check: not collected. | Private per-worktree, including when `verifyStoreIntegrity` is enabled.                                                                                                                                               |
| `.cache/yarn`                             | Package archive cache                                                 | **Not verified on use** against an independently trusted digest for every supported format/configuration. Installed Yarn generation/settings and corrupt-entry check: not collected.                                                                                                                                                                     | Read-only or private per-worktree.                                                                                                                                                                                    |
| `go/pkg/mod/cache/download`               | Module download cache: ZIPs and metadata                              | **Not verified on use** against a trusted digest for every cache read. Normal cached ZIP use may check `.ziphash` against `go.sum` without rehashing the ZIP; `go mod verify` separately rehashes the ZIP against the digest in the cache. Installed Go version/settings and corruption check: not collected.                                            | Private per-worktree unless the actual bytes are authenticated against a trusted digest outside the writable cache. Do not count `go mod verify` against a cache-stored digest as independent authentication.         |
| `go/pkg/mod` extracted module directories | Extracted module source                                               | **Not verified on use** for execution against an independent trusted digest. `go mod verify` compares against cache-stored digests, not a new external trust root.                                                                                                                                                                                       | Private per-worktree.                                                                                                                                                                                                 |
| `.cache/go-build`                         | Compiled build outputs                                                | **Not verified on use** against an independent trusted digest established by this review. Installed Go version/settings and corrupt-entry check: not collected.                                                                                                                                                                                          | Private per-worktree.                                                                                                                                                                                                 |
| `.cache/pip`                              | HTTP response cache and built wheels                                  | **Not verified on use** generally; hash-checking mode does not establish that ordinary cache reads are always checked against a trusted lock hash. Installed pip version/settings and corrupt-entry check: not collected.                                                                                                                                | Private per-worktree unless every consumed artifact is checked against an independent trusted digest.                                                                                                                 |
| `.cache/uv`                               | Download and build cache                                              | No general on-use check established; classify as **not verified on use**. Installed uv version/settings and corrupt-entry check: not collected.                                                                                                                                                                                                          | Private per-worktree.                                                                                                                                                                                                 |
| `.m2/repository`                          | Downloaded artifacts and metadata                                     | **Not verified on use** for all local artifact reads against independent trusted checksums. Installed Maven/Resolver versions/settings and corrupt-entry check: not collected.                                                                                                                                                                           | Private per-worktree unless verification is configured and validated for every consumed artifact.                                                                                                                     |
| `.gradle/caches`                          | Downloaded artifacts and metadata                                     | **Not verified on use** by cache alone. Dependency verification needs project verification metadata. Installed Gradle version/settings and corrupt-entry check: not collected.                                                                                                                                                                           | Private per-worktree unless dependency verification is enabled and validated.                                                                                                                                         |
| `.cache/nix`                              | Nix client cache data, not immutable `/nix/store`                     | **Not verified on use** established for this cache root. Installed Nix version/settings and corrupt-entry check: not collected.                                                                                                                                                                                                                          | Read-only or private per-worktree; never infer writable safety from store-path verification.                                                                                                                          |
| `.cache/prek`                             | Hook framework environments/cache                                     | **Not verified on use** established. It is omitted from `auto_cache_mounts()` and is isolated by host `build_cache.rs`; installed version/settings and corrupt-entry check: not collected.                                                                                                                                                               | Retain sandbox-private writable copy created by `build_cache.rs`.                                                                                                                                                     |
| `.cache/pre-commit`                       | Hook framework environments/cache                                     | **Not verified on use** established. It is omitted from `auto_cache_mounts()` and is isolated by host `build_cache.rs`; installed version/settings and corrupt-entry check: not collected.                                                                                                                                                               | Retain sandbox-private writable copy created by `build_cache.rs`.                                                                                                                                                     |
| `.cache/sccache`                          | Compiler cache data                                                   | **Not verified on use** against an independent trusted digest established here. It is omitted from `auto_cache_mounts()`; `build_cache.rs` maps sandbox sccache data to an isolated cache root when its policy activates. Installed version/settings and corrupt-entry check: not collected.                                                             | Keep sandbox-private via `build_cache.rs`; do not expose the host cache writable to sandbox processes.                                                                                                                |

The table covers all 16 inventory roots. It splits `go/pkg/mod` into the
requested download cache and extracted modules, and `.npm` at `_cacache` to
describe their distinct trust boundaries. It includes the three private cache
paths absent from the 13-entry helper. Their handling is based on the current
`crates/thegn-host/src/build_cache.rs` implementation; the installed tool
versions and actual settings still need to be recorded on a benchmark host.

### Documentation reviewed

- Cargo states that cached downloaded `.crate` archives are not checksum
  validated again and distinguishes archives from extracted sources:
  [Cargo registry data](https://doc.rust-lang.org/stable/nightly-rustc/cargo/sources/registry/trait.RegistryData.html),
  [Cargo Home](https://doc.rust-lang.org/cargo/guide/cargo-home.html).
- Go documents the separate `go mod verify` check for cached archives and
  extracted directories:
  [Go Modules Reference](https://go.dev/ref/mod#go-mod-verify).
- npm documents cacache integrity relative to data inserted into the cache:
  [npm cache](https://docs.npmjs.com/cli/v11/commands/npm-cache/#details).
- pnpm documents `verifyStoreIntegrity` and its mutually trusted writer
  assumption: [pnpm store settings](https://github.com/pnpm/pnpm/blob/main/pnpm/docs/settings/store.md#verifystoreintegrity).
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

Environment inspection commands recorded by the initial pass:
`findmnt -T . -o TARGET,FSTYPE,OPTIONS`, `bwrap --version`, and command-path
checks for `mkfs.btrfs`, `mkfs.xfs`, and `mkfs.ext4`. The requested cargo/npm
workloads and filesystem correctness commands were not run due to the lane's
explicit no-build/no-test constraint. Resume on an authorized benchmark host
to record corpus sizes and exact harness commands, collect repeated timings on
all three filesystems, determine loop-image feasibility, run the overlay
correctness checks, inspect installed package-manager versions/settings, and
perform isolated corruption experiments.
