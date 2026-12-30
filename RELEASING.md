# Releasing thegn

thegn versions follow SemVer with pre-release tags: `0.1.0-alpha.N` →
`0.1.0-beta.N` → `0.1.0`. Releases are tagged `v<version>` on `main`.

## Cutting a release

1. **Bump the version.** Edit `[workspace.package] version` in the root
   `Cargo.toml`, run `cargo build --workspace` to refresh `Cargo.lock`, and
   commit (`chore(release): v<version>`).
2. **Update the changelog.** Move the `## [Unreleased]` items under a new
   `## [<version>] — <date>` heading in `CHANGELOG.md`; add the compare/tag
   links at the bottom.
3. **Land on `main`** (via `thegn land` / the merge queue) and pull.
4. **Verify the x86_64 Nix bridge before tagging.** On an x86_64-linux-capable
   Nix builder, run `nix build .#packages.x86_64-linux.thegn-musl` (or dispatch
   `ci.yml`, whose x86_64 job builds this package and `.#default`). This check is
   required even when `just nix-build-full` passes locally on a different
   architecture: that build may not evaluate or build the x86_64 bridge.
   `nix profile install github:blakeashleyjr/thegn` gives users `.#default`,
   bridge included, so the bridge derivation must be proven before a tag even
   though no release asset comes from it.
5. **Rehearse the build locally** before tagging. Every archive must carry the
   resident bridge `thegn-musl`: the workflow's `bridge` job builds it once and
   each target archive includes it; `just release-artifacts` takes it from
   `THEGN_BRIDGE_BINARY` or the `just bridge` output and refuses to build
   without one.

   ```sh
   just release-artifacts v<version>   # local archive + checksum
   just release-verify v<version>      # strict archive validation + local run
   ```

   `release-verify` runs the package job's strict archive validator for this
   host's target, then checks that the binary runs here. It refuses a Linux
   binary whose ELF interpreter is under `/nix/store`, because that binary
   depends on this host's Nix store; pass `host_only=1` to allow it with a loud
   warning while still validating the archive. A Nix-shell build does not prove
   portability to ordinary Linux distributions. On Linux, no local rehearsal
   covers the musl or darwin legs (a Mac rehearses only the darwin archive);
   the deb/rpm assets and provenance attestations can be rehearsed only from a
   CI draft release.

   The package renderer consumes the generated checksum; no release version or
   digest is pasted into a formula or package manifest.

   After downloading a draft release's `.deb`/`.rpm` assets and manifest with
   `gh release download <tag> --pattern 'thegn_*_amd64.deb' --pattern 'thegn-*-1.x86_64.rpm' --pattern 'thegn-<tag>-manifest.json'`,
   verify the manifest attestation first with
   `gh attestation verify thegn-<tag>-manifest.json --repo blakeashleyjr/thegn`, then run
   `just rehearse-packages deb=... rpm=... manifest=thegn-<tag>-manifest.json`. For the upgrade leg, also pass
   `previous_deb=... previous_rpm=... previous_manifest=thegn-<previous-tag>-manifest.json` after downloading and
   verifying that manifest's attestation. The rehearsal refuses any package not recorded byte-for-byte in its release
   manifest. Attach the generated JSON evidence to THE-52. The standalone `.deb` / `.rpm` channel row changes only after a
   passing evidence record exists.

   ```sh
   just rehearse-packages deb=thegn_<version>_amd64.deb rpm=thegn-<version>-1.x86_64.rpm manifest=thegn-<tag>-manifest.json
   ```

6. **Pass the pre-tag candidate gate.** Dispatch CI
   for the exact `main` commit you intend to tag, with the opt-in jobs enabled.
   The Linux job builds the GNU release candidate with the 2.28 glibc floor,
   then runs `just release-gate` against it. That gate runs release-feature
   clippy, a macOS and Windows typecheck of `thegn-host` (each job covers the
   target the other cannot), every shell leg of `just test`, `just smoke`, and
   the first-run smoke plus its harness test in the release Ubuntu image. The
   macOS job builds the Darwin release candidate and runs the first-run smoke
   and harness test under the isolated `nobody` account.

   ```sh
   gh workflow run ci.yml --ref main -f extras=true
   gh run list --workflow ci.yml --limit 1
   gh run watch <run-id> --exit-status
   gh run view <run-id> --json headSha
   ```

   Do not tag unless both `release-smoke-linux` and `macos` completed
   successfully and `headSha` equals the commit being tagged. The release
   workflow independently checks for a successful `macos` job from a
   `workflow_dispatch` CI run on its resolved commit before admitting any
   release operation, so a missing or failed Darwin result also blocks release
   admission. While `ci.yml` is disabled, a native `cargo build -p thegn-host
--bin thegn` on a Mac at that commit can stand in: record it with
   `gh api repos/OWNER/thegn/statuses/<sha> -f state=success -f context=darwin-native-build`. `just smoke` remains
   the ordinary local and pre-push gate; the container-only release check is
   run by this pre-tag workflow so ordinary Linux development does not require
   Docker.

7. **Run the local sandbox red-team matrix before tagging.** The release host
   matrix requires Linux bwrap with working user namespaces and Docker, plus
   macOS Docker and Podman. If Colima is installed, its Docker socket is tested
   as a separate endpoint. Set `TMPDIR` to a writable directory outside `/tmp`
   because the sandbox gives `/tmp` a private mount. The recipe pulls the
   digest-pinned fixture image before the offline policy probes, then runs both
   test targets even if one fails.

   Linux release host:

   ```sh
   export TMPDIR="$(mktemp -d /var/tmp/thegn-sandbox-redteam.XXXXXX)"
   bwrap --unshare-user --ro-bind / / /bin/true
   docker info
   just sandbox-redteam
   ```

   macOS release host (Docker Desktop and Podman must both answer):

   ```sh
   export TMPDIR="$(mktemp -d /var/tmp/thegn-sandbox-redteam.XXXXXX)"
   docker info
   podman info
   just sandbox-redteam
   ```

   When Colima is installed, also select its Docker daemon explicitly. The
   default Colima socket path is shared with the test by `-H`:

   ```sh
   colima status
   docker -H "unix://$HOME/.colima/default/docker.sock" info
   THEGN_SANDBOX_REDTEAM_COLIMA_SOCKET="unix://$HOME/.colima/default/docker.sock" just sandbox-redteam
   ```

   `THEGN_REQUIRE_SECURITY_TESTS=1` makes each required runtime prerequisite a
   failure when unavailable. The recipe requires Docker on Linux and Docker plus
   Podman on macOS; the Colima pass is required only when its socket is supplied.

8. **Tag + push.**

   ```sh
   git tag -a v<version> -m "thegn v<version>"
   git push origin v<version>
   gh run list --workflow release.yml --branch main --limit 5
   scripts/release-alpha.py watch <run-id>
   ```

   The checked-in release watcher polls the same run until it completes, retries
   transient GitHub reads, and stops when the run concludes with a failure.

   Release tags must be annotated, SemVer-shaped, and equal
   `v<workspace version>`. The `admit` job runs in the protected
   `release-admission` environment; no job with write permission starts until
   that approval. One-time owner setup: create `release-admission` with a
   required reviewer and a deployment rule allowing the protected `main`
   branch and `v*` tags, and create a tag ruleset that restricts creating,
   updating, and deleting `v*` tags to maintainers.

   The [`release`](.github/workflows/release.yml) workflow builds the `thegn`
   binary for **x86_64 linux (gnu + musl)** and **aarch64-apple-darwin** in
   read-only jobs. One upload broker receives the workflow artifacts, verifies
   the exact expected asset set and every SHA-256 checksum, rechecks the
   admitted tag, then publishes the archives and checksums to a **draft**
   GitHub Release. The broker also adds `thegn-<tag>-release.json`, recording
   the tag, tag object, commit, workflow SHA, run id, and sorted asset digests.
   Each archive receives keyless GitHub build-provenance attestation. The upload
   broker publishes the SHA-256 digests of every archive, checksum, and release
   record as a job output; the package job likewise publishes digests of the deb,
   rpm, and four rendered metadata assets it builds. These outputs bind consumers
   to bytes held by each producing job, independently of the mutable draft
   release. Before provenance verification or validation, the package job compares
   every downloaded archive and checksum against the upload broker's digests and
   refuses any mismatch. It then verifies every downloaded archive against the
   `release.yml` signer workflow and the signing run's `github.sha`, then
   `release.py verify-attestation` checks every attestation's repository, signer
   workflow, source commit, GitHub-hosted runner, run and subject digest. The
   upload job has already checked the tag against the admitted
   commit before creating the attestations. Downloaders can verify an archive
   with:

   ```sh
   gh attestation verify thegn-v<version>-<target>.tar.gz \
     --repo blakeashleyjr/thegn
   ```

   After the complete archive matrix succeeds, the package job downloads only
   that tag's draft assets, validates every active archive/checksum pair, and
   renders the Homebrew formula, AUR `PKGBUILD`, and nfpm specs from
   `packaging/release.json`. It then adds deterministic
   `thegn_<version>_amd64.deb` and `thegn-<version>-1.x86_64.rpm` assets plus
   the rendered metadata to the same draft. Before nfpm runs, the package job
   stages only the admitted Linux archive members through `release.py stage`,
   re-checking the archive against the upload broker's trusted digest without
   system `tar` extraction. It then rehashes the binary and licenses inside
   both built packages against those staged bytes before upload. The `.deb`
   and `.rpm` are **standalone release assets**; there is no hosted apt or rpm update
   repository.

   The package job also publishes `SHA256SUMS`, containing the sorted SHA-256
   digests of the four tarballs, the `.deb`, the `.rpm`, and the third-party
   notices file. Download the assets into one directory and run
   `sha256sum -c SHA256SUMS` to check them together; the per-archive `.sha256`
   sidecars remain available. It also publishes
   `thegn-<tag>-THIRD_PARTY_NOTICES.md`, copied from `THIRD_PARTY_NOTICES.md`
   at the admitted commit. Both files are bound by `verify-manifest` like every
   other release asset. `SHA256SUMS` is an integrity convenience; provenance
   comes from the attestation of each archive and of the manifest, not from the
   sums file by itself. The tarballs already contain `LICENSE-MIT`,
   `LICENSE-APACHE`, and `README.md`. Third-party notices travel as a separate
   asset until the archive layout contract is extended.

   windows-msvc is still out of the release matrix. Run 45091904082 passed the
   workspace check but failed to compile the service test target before IPC
   assertions; the Unix-only callers were gated in `7bfff6e660`. Run
   the later attempt recorded in `677e917975` passed named-pipe and Job-Object
   tests but timed out during release linking with the former 40-minute
   producer budget. The current
   producer budget is 90 minutes. Add a target only after the complete CI
   producer-and-consumer gate and interactive Windows validation are green.
   Check the package job's
   summary for its exact outputs and target/checksum mapping. The
   `verify-manifest` job is the completeness proof: it checks the exact asset
   set, then requires every release asset to match the digest output of its
   producer. It also checks archive attestations, checksums, and the upload
   record, then attaches the deterministic `thegn-<tag>-manifest.json`. Write
   After `verify-manifest` is green and the manifest is attached, write the
   release notes in the draft, then dispatch `release.yml` from `main` with
   `operation=publish-release` (for example,
   `gh workflow run release.yml --ref main -f tag=v<version> -f operation=publish-release`).
   The protected workflow downloads and verifies
   the complete exact asset set, verifies the manifest attestation and live
   tag identity, then publishes the draft. Build, release-publication, and
   external-publication runs share one tag-scoped concurrency group.
   Pre-release tags (`-alpha.N` / `-beta.N`) are auto-marked as a prerelease
   by the workflow — no manual checkbox needed.

   > **Warning — retrying a failed run.** If a build leg fails, the broker does
   > not publish any archives. Use **"Re-run failed jobs" on the original
   > workflow run** so the leg and broker reuse its admitted generation.
   > Existing draft assets are reused only when their GitHub SHA-256 digest
   > matches the exact local bytes; conflicting or unverifiable assets stop the
   > workflow without replacement. A fresh workflow run cannot take over a
   > draft whose release record names another run. Keep the draft notes, then
   > use the original run for retries. Do not publish a draft from the GitHub
   > UI during normal release work. Manual UI publication is break-glass only:
   > stop every queued or running workflow for that tag first, then never
   > resume or dispatch a producer against that draft. Ordinary release work
   > never deletes or demotes a published release; cut a new tag to rebuild a
   > published version.

   **Emergency release retraction.** Retraction is a separate audited
   [`retire-release`](.github/workflows/retire-release.yml) workflow. Dispatch
   it from `main`, enter the published tag, and type `RETRACT <tag>` exactly.
   The `release-retirement` environment must have required reviewers configured;
   the workflow refuses drafts and removes only the GitHub Release and its
   assets, retaining the Git tag. Treat the policy as unqualified until the
   repository owner verifies the required reviewers in repository Settings →
   Environments → `release-retirement` and records the confirmation and date
   in the THE-423 handoff. Keep the workflow run URL with that record; its
   approval event and step summary are the retirement audit evidence. Do not
   dispatch the path before the owner check, or use it for routine retries or
   replacement builds.

   **Moving the owner's stable instance.** Once the release is PUBLISHED (not a
   draft: `thegn-release` fetches the published gnu archive), edit both thegn
   inputs of the system flake to the new tag: the `thegn` url and both places in
   the `thegn-release` archive URL (input shape in the
   [README](README.md#nix--home-manager-recommended)). Then update the lock and
   rebuild:

   ```sh
   nix flake update thegn thegn-release
   sudo nixos-rebuild switch --flake .#<host>
   ```

   **First release note.** The first stable tag must carry a database schema at
   least as new as the DB that the old `just live` installs already migrated
   (schema 116 at `main` 5f8110ee1); otherwise the stable binary refuses the
   existing state.

9. **Publish AUR metadata only after the draft is published.**
   The `publish-release` operation automatically verifies and publishes the
   formula to `blakeashleyjr/homebrew-thegn` in the same workflow run. Approve
   the `package-publication-homebrew` environment when prompted. It durably
   records and verifies Homebrew's own intent and outcome; it does not wait for
   an AUR intent. To publish AUR, run one `publish-external` dispatch; it
   prepares both Homebrew and AUR intents before either paired publisher can
   push, and safely resumes the Homebrew generation already recorded by
   `publish-release`.
   These operations are isolated from `create-release`, so they cannot change
   any release asset. Each publisher refuses to proceed unless the release
   manifest is present, its attestation verifies, it names the requested tag,
   and its formula or `PKGBUILD` entry matches the downloaded file's digest.
   Approve the `package-publication-aur` environment when publishing AUR. Each
   protected environment has a required reviewer and only its matching deploy
   key.

   The credential-free `aur-srcinfo` job downloads `PKGBUILD` from the
   published release and runs `makepkg --printsrcinfo`, then passes `PKGBUILD`
   and `.SRCINFO` to the AUR publisher as an artifact. The Homebrew publisher
   pushes `Formula/thegn.rb` to the configured tap. The AUR publisher checks
   the artifact's `PKGBUILD` against the release asset before pushing both
   files to the AUR `thegn-bin` repository without interpreting the PKGBUILD.
   Each publisher records its cloned branch tip and uses a force-with-lease
   push against that observed tip, then verifies the remote branch with
   `git ls-remote`. The per-target job summary reports the committed old and
   new OIDs, an unchanged tip, or a failure and the observed remote state, so a
   Homebrew success and AUR failure are visible separately.
   Re-dispatching the same tag resumes an approved candidate only while the
   target still has its stored old tip. A tip already at the candidate is
   verified; any other tip is reported as divergent and left untouched.
   Reconciliation can be invoked independently after a lost push response or
   receipt:

   ```sh
   ledger_remote="https://x-access-token:${RELEASE_LEDGER_TOKEN}@github.com/${GITHUB_REPOSITORY}.git"
   python3 packaging/release.py publication-reconcile \
     --remote "$ledger_remote" --tag "v<version>" \
     --homebrew-remote "git@github.com:<owner>/homebrew-thegn.git" \
     --aur-remote "ssh://aur@aur.archlinux.org/thegn-bin.git"
   ```

   The command prints JSON. It exits with status 0 when both targets are
   complete and status 1 when publication remains partial.

   Run it with read access to both registries and write access to the
   publication ledger. It verifies exact registry tips and metadata before
   recording receipts; a pending target remains eligible for a later
   `publish-external` dispatch.

   Publication remains visibly pending until this one-time checklist is done:
   - Configure the `release-publication-ledger/*` ruleset for creation,
     updates, deletion and non-fast-forward writes. Restrict bypass to the
     dedicated ledger writer. Configure repository variables
     `RELEASE_LEDGER_RULESET_ID` and `RELEASE_LEDGER_WRITER_ACTOR_ID`, plus
     secret `RELEASE_LEDGER_TOKEN` for that writer with repository contents
     write and administration read access. The publisher stops if the active
     ruleset does not match this policy. Because the token has repository-wide
     contents access, protect other source refs so this writer cannot update
     them.
   - The public `homebrew-thegn` tap repository exists. Create the AUR package
     repository named `thegn-bin`.
   - Add separate write-enabled deploy keys scoped only to the tap and AUR
     package repositories. They are not artifact-signing keys and have no write
     access to this source repository.
   - Create protected GitHub environments `package-publication-homebrew` and
     `package-publication-aur`, each with a required reviewer. Store only
     `HOMEBREW_TAP_DEPLOY_KEY` in the Homebrew environment and only
     `AUR_DEPLOY_KEY` in the AUR environment.
   - Create the `release-retirement` environment with required reviewers. Do
     not grant its approval role to routine release automation.
   - Set `HOMEBREW_TAP_REPOSITORY` to `<owner>/homebrew-thegn` in the
     `package-publication-homebrew` environment.
   - Rehearse both generated outputs locally: install from a disposable local
     tap and run `makepkg --printsrcinfo` plus `makepkg` in a disposable AUR
     checkout.
   - Add the `aur.archlinux.org` host key to `.github/known_hosts` after
     checking it against the fingerprints published on the AUR home page with
     `ssh-keygen -lf`.
   - Only after the Homebrew rehearsal passes, set repository variable
     `PACKAGE_PUBLICATION_ENABLED=true`; the next `publish-release` operation
     will publish the formula and record a Homebrew-only ledger intent and
     outcome. After AUR rehearsal, `publish-external` records the AUR intent,
     requires both intents before either paired update, and safely verifies
     Homebrew against its previously recorded generation.

   If any flag, repository, or credential is absent, the workflow emits an
   explicit warning containing this setup checklist and pushes nothing. It
   never reports Homebrew or AUR as live merely because package metadata was
   rendered.

   Modern Homebrew **refuses to install a formula from a file path** ("Homebrew
   requires formulae to be in a tap"), so there is no `brew install --formula
./thegn.rb` shortcut. To rehearse before enabling publication, make a local
   tap and copy the generated release asset into it:

   ```sh
   brew tap-new blakeashleyjr/thegn                   # scaffolds Formula/
   cp thegn-v<version>-homebrew.rb \
     "$(brew --repository blakeashleyjr/thegn)/Formula/thegn.rb"
   brew install blakeashleyjr/thegn/thegn
   brew uninstall thegn && brew untap blakeashleyjr/thegn   # when done
   ```

## Release notes template

Write each public release's notes from this template. Fill in the outcomes and
the schema versions for that release; write highlights from the user-facing
CHANGELOG entries rather than copying them.

```markdown
## Highlights

- [User outcome]
- [User outcome]
- [User outcome]

## Channel

| Channel statement | Details                                                                                                                                                                                                                                                                    |
| ----------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| This build        | **stable** channel                                                                                                                                                                                                                                                         |
| Experimental      | Remote worktrees, cloud providers, and placement are compiled in but off unless you opt into the dev channel via `.#dev` or `THEGN_CHANNEL=dev`. Plugin app tabs and voice are stable (voice is opt-in; native dictation ships in the Nix package and macOS release only). |

## Platforms

| Platform or package                           | Support                                                                                  |
| --------------------------------------------- | ---------------------------------------------------------------------------------------- |
| Linux x86_64 GNU and musl tarballs; Nix flake | Supported                                                                                |
| aarch64-apple-darwin tarball; Homebrew tap    | Supported (tarball unsigned; see the macOS first-launch command)                         |
| Windows                                       | Deferred; no binary is provided. An opt-in CI candidate artifact is not a release asset. |

## Install

- Tarball: download the platform archive and its matching `.sha256` sidecar into a private staging directory. Require the sidecar entry named exactly `thegn-<tag>-<target>.tar.gz`, verify that archive's digest with `sha256sum` or `shasum -a 256`, then verify provenance with `gh attestation verify` before extraction or installation. Follow the tested commands in [README.md](README.md#prebuilt-binary-no-nix).
- Nix: `nix profile install github:blakeashleyjr/thegn`.

## Upgrading and your data

thegn keeps its state in a local SQLite database and migrates it forward automatically on first launch of a newer build. An older binary refuses to run against a database written by a newer thegn; the message begins `database schema v<N> was written by a newer thegn than this build`. Downgrading requires the pre-upgrade backup. Back up the state directory before upgrading; `thegn doctor` prints its location. Git remains the source of truth for worktrees and branches, but sessions, layout, and caches are not all reconstructible from git. Restart the host and daemon after upgrading. Schema change: `schema vOLD -> vNEW` (fill in the versions for this release; write “no schema change” when applicable).

## macOS first launch

For a browser-downloaded tarball, run `xattr -dr com.apple.quarantine ./thegn` before first launch. The archive is unsigned and macOS quarantines browser downloads.

## Known issues

See [KNOWN_ISSUES.md](KNOWN_ISSUES.md).

## Full changelog

See [CHANGELOG.md](CHANGELOG.md).
```

## Public-alpha release rehearsal checklist

- [ ] Version bumped and `CHANGELOG.md` has a dated release heading.
- [ ] `just third-party-notices` regenerated the notices, `just third-party-notices-check` reports them up to date, and `just test-third-party-notices` is green. The `release` workflow's `completions` job repeats the check on the admitted commit, so a stale file fails the run before upload.
- [ ] `just nix-build-full`, `just release-artifacts v<version>`, and `just release-verify v<version>` are green.
- [ ] The `release` workflow run is green end to end, including `verify-manifest`.
- [ ] The draft has the exact asset set, including `SHA256SUMS` and `thegn-<tag>-THIRD_PARTY_NOTICES.md`.
- [ ] `sha256sum -c SHA256SUMS` passes in a clean download directory.
- [ ] `gh attestation verify` passes for one archive and for the manifest.
- [ ] `bash test/install-plan.sh` passes, including the valid-archive corrupt-checksum, mispaired-sidecar, macOS `shasum` fallback, and failed-attestation cases.
- [ ] The clean-install fixture matrix records good, corrupt, truncated, wrong-architecture, same-version rerun, previous-version upgrade, and rejection-with-existing-install results for Debian, Ubuntu, Fedora, and Alpine; each successful leg also records the PATH hint.
- [ ] `just lint` passes its ShellCheck gate (`justfile:933`); record that result with each platform rehearsal.
- [ ] The Mac builder runs the README Apple-silicon tarball commands with `TARGET=aarch64-apple-darwin`, then records first launch, rerun, and upgrade results. Record `brew install blakeashleyjr/thegn/thegn`, `nix run github:blakeashleyjr/thegn`, `nix profile install github:blakeashleyjr/thegn`, and `nix flake install github:blakeashleyjr/thegn` rehearsals with their first-launch and upgrade outcomes.
- [ ] Clean-host rehearsals are recorded for the GNU tarball, musl tarball, and Nix flake, covering install, first launch, upgrade over the previous alpha, and uninstall. The macOS batteries Finder evidence belongs to [the `add-batteries-included-bundles` change](openspec/changes/add-batteries-included-bundles/tasks.md) and is tracked in [the macOS rehearsal record](docs/release/macos-finder-rehearsal.md); run its smoke check with `bash test/macos/batteries-finder-smoke.sh` on macOS.
- [ ] Linux batteries rehearsal is recorded from a clean x86_64 Linux VM for
      `nix run github:blakeashleyjr/thegn/<tag>#batteries` and
      `./install.sh --batteries`, including a previous-tag upgrade, launch,
      uninstall, the selected terminal/font/config inputs, and byte-for-byte
      preservation of a pre-existing Alacritty config. Use
      `test/clean-batteries-vm.sh <tag> <previous-tag>` from a checkout exactly
      at `<tag>`; attach its complete output to the release record.
- [ ] `bash scripts/first-run-net-trace.sh` (or `just net-trace`) ran on the release binary and its summary is attached.
- [ ] Release notes are written from the template above.
- [ ] The `release-admission` environment and the `v*` tag ruleset are confirmed.
- [ ] Publish the draft only after every item above is complete.

A published tag is never moved or deleted: a mistake gets a new tag.

## Install paths this enables

### Linux batteries clean-VM evidence

The batteries VM rehearsal is a release gate and has not been performed by this
change. Do not record either Linux batteries path as clean-host verified until
the smoke script passes on the release pair being published. Use a disposable
x86_64 Linux VM with Nix flakes enabled (`nix-command` and `flakes`), `gh`,
`git`, `sha256sum`, `tar`, `python3`, Fontconfig (`fc-cache`, `fc-match`),
`xvfb-run`, and Xvfb. Install the VM's normal Alacritty build prerequisites
(Rust/Cargo, CMake, pkg-config, Fontconfig, FreeType, and xkbcommon development
packages) if no host Alacritty is available. Before isolating HOME, run
`gh auth login` in the VM and verify `gh auth status`; the account needs access
to download the draft release assets and verify their attestations. The script
preserves the ordinary GitHub CLI config path through `GH_CONFIG_DIR` while it
uses a private HOME for all install effects. Use credentials with read/download
access for the draft release and attestation verification only; publication or
asset-write access is not needed.

Run from a clean checkout exactly at the release tag, with the previous tag's
commit available locally for staging its installer and configuration:

```sh
git checkout --detach v<version>
VM_IMAGE=<exact-vm-image-id> test/clean-batteries-vm.sh v<version> v<previous-version>
```

The script verifies both generation manifests and their attestations, checks the
GNU archive and checksum sidecar digest and size against each manifest, then
verifies each archive's provenance against that generation. Nix resolves each
flake by the verified commit. The standalone path stages `install.sh` and
`config/` from each verified source commit and invokes
`install.sh --batteries --verified-binary <archive-binary>`, which must install
the exact supplied archive bytes without building Thegn. The script launches
both generations before and after upgrade, records their child versions and
selected terminal/font/config paths, and compares valid pre-existing Alacritty
and Fontconfig fixtures byte-for-byte after installation, launch, upgrade, and
uninstall. It also checks that removal deletes the Nix profile launcher and the
standalone launchers, battery marker, and owned font files. Its complete output
records both release generations, the VM image, distro, exact commands, and
observed components. No clean-VM transcript is recorded yet.

The commands exercised by the script are:

```sh
nix flake metadata github:blakeashleyjr/thegn/<verified-previous-commit> --json
nix flake metadata github:blakeashleyjr/thegn/<verified-current-commit> --json
nix build github:blakeashleyjr/thegn/<verified-previous-commit>#batteries --no-link --print-out-paths
nix build github:blakeashleyjr/thegn/<verified-current-commit>#batteries --no-link --print-out-paths
xvfb-run -a nix run github:blakeashleyjr/thegn/<verified-previous-commit>#batteries -- --version
xvfb-run -a nix run github:blakeashleyjr/thegn/<verified-current-commit>#batteries -- --version
nix profile install --profile <profile> github:blakeashleyjr/thegn/<verified-previous-commit>#batteries
xvfb-run -a <profile>/bin/thegn-batteries --version
nix profile remove --profile <profile> --all
nix profile install --profile <profile> github:blakeashleyjr/thegn/<verified-current-commit>#batteries
xvfb-run -a nix run github:blakeashleyjr/thegn/<verified-current-commit>#batteries -- --version
xvfb-run -a <profile>/bin/thegn-batteries --version
nix profile remove --profile <profile> --all
nix build github:blakeashleyjr/thegn/<verified-current-commit>#batteries --no-link --print-out-paths
(cd <previous-generation-checkout> && ./install.sh --batteries --verified-binary <previous-attested-archive-binary> "$HOME/.local/bin")
xvfb-run -a "$HOME/.local/bin/thegn" --version
xvfb-run -a "$HOME/.local/bin/tg" --standalone --version
(cd <current-generation-checkout> && ./install.sh --batteries --verified-binary <current-attested-archive-binary> "$HOME/.local/bin")
xvfb-run -a "$HOME/.local/bin/thegn" --version
xvfb-run -a "$HOME/.local/bin/tg" --standalone --version
(cd <staged-release-checkout> && ./install.sh --uninstall "$HOME/.local/bin")
```

For the upgrade leg, the script first installs the verified previous archive,
launches it, and then installs the verified current archive through the same
verified-binary entry point. The Nix path bundles `thegn`, Alacritty,
Fira Code Nerd Font, and generated Fontconfig state, and creates a writable
user-local Alacritty config only when absent. The non-Nix path reuses host
Alacritty or installs pinned Alacritty user-locally, installs Fira Code Nerd
Font under user data, and creates its user-local Alacritty config only when
absent; host build dependencies remain delegated. The smoke output, rather
than this component declaration, is the evidence of what a specific release
actually launched.

On the supported x86_64 Linux platform, the advertised install paths are Nix,
source installation, and the x86_64 Linux release archives. Nix and source
paths on other platforms remain best-effort where README says so. The release
workflow can render other outputs without making them supported channels:

| Channel                           | Current decision                                                                                                                 |
| --------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| Homebrew tap                      | live: `blakeashleyjr/homebrew-thegn`; the formula is copied from the release's `*-homebrew.rb` asset after each release          |
| AUR                               | pending owner setup (publication environment, AUR host key) and same-release clean-host rehearsal                                |
| standalone `.deb` / `.rpm` assets | standalone assets, unrehearsed, not a supported channel; clean-system install, upgrade, and uninstall rehearsal still required   |
| Scoop / winget                    | deferred until THE-140's Windows artifact gate and THE-145's interactive parity evidence are green                               |
| hosted apt/rpm repositories       | deferred through the public-alpha cycle; their operational ownership is not justified while standalone assets remain unrehearsed |
| crates.io / `cargo binstall`      | deferred through the public-alpha cycle; source installs use this repository and no crate-publication contract is accepted       |

Enabling one of the deferred channels requires a separate bounded change with
an owner, credentials/operational model, and rehearsal evidence. It is not an
automatic consequence of producing another archive.

- **Release tarball** — the supported Linux x86_64 install path. Download the
  linux-gnu or linux-musl archive and its `.sha256` sidecar from the release
  page, or use `SHA256SUMS` as a one-file alternative (with
  `sha256sum -c --ignore-missing SHA256SUMS` when you downloaded only some of
  the files), verify the checksum and
  build-provenance attestation, then extract
  `thegn` onto `PATH`. The aarch64-apple-darwin archive is supported; on macOS
  see the Gatekeeper note below. Runtime requires `git`; `gh` and `ssh` are used
  as needed for integrations, and `lazygit` is optional. Diff highlighting is
  built in.
- **Nix** — `nix profile install github:blakeashleyjr/thegn` (works off any ref,
  no release needed). The flake has no private inputs, so this works for anyone;
  keep it that way — adding a private input silently breaks this path for
  everyone but the maintainer.
- **From source** — from a thegn source checkout, `./install.sh` (needs
  Rust/Cargo). It is not included in the release archive. On macOS it also
  generates the `thegn.app` launcher; `just macos-app` does the same for the
  other paths.
- **Homebrew** — `brew install blakeashleyjr/thegn/thegn`, from the
  `blakeashleyjr/homebrew-thegn` tap. After each release, copy the release's
  `thegn-v<version>-homebrew.rb` asset to `Formula/thegn.rb` in the tap and
  push.
- **AUR** — pending the owner's one-time setup (publication environment and
  AUR host key) and clean-host rehearsal.

## macOS code signing and notarization — the decision

**thegn does not sign or notarize its releases, and its macOS
install paths are chosen so that they do not require it.** (Precisely: arm64
binaries are _ad-hoc_ signed by the linker — `codesign -dv` reports
`adhoc, linker-signed` —
because Apple silicon requires a signature to execute at all. That is not a
Developer ID signature and does not satisfy notarization; `spctl -a` rejects the
binary either way.) Notarization requires a paid
Apple Developer account ($99/yr), a Developer ID certificate held as a CI
secret, and a `notarytool` submit-and-staple step on every release. That is a
recurring cost and a key-management burden for an alpha project.

What that decision costs, precisely:

- **Homebrew — unaffected.** Homebrew does not attach
  `com.apple.quarantine` to formula downloads, so an unsigned binary installed
  with `brew` opens normally.
- **Nix — unaffected.** Same reason: the store path is not quarantined.
- **`./install.sh` / `just macos-app` — unaffected.** The `thegn.app` bundle is
  generated on the user's own machine, so it carries no quarantine attribute.
  This is _why_ the bundle is generated rather than shipped.
- **A tarball downloaded through a browser — affected.** It is quarantined, and
  the first launch **hangs on a Gatekeeper dialog** rather than failing fast
  (verified on macOS 15: the process sits there until the dialog is answered).
  Clearing the attribute first avoids it:

  ```sh
  xattr -dr com.apple.quarantine ./thegn
  ```

  Do that **before** the first run. Once macOS has denied a binary, the verdict
  is cached by `syspolicyd` and removing the attribute afterwards may not be
  enough — the binary keeps stalling. Recovering then means approving it under
  System Settings → Privacy & Security, or re-extracting to a fresh path.

Revisit this when either becomes true: a macOS `.app` or `.pkg` is distributed
directly (a Homebrew _Cask_ would need it), or enough users are hitting the
quarantine prompt that the support cost exceeds the certificate's.

## Deferred release channels

- **AUR** is pending the owner's one-time publication setup and a clean-host
  rehearsal: the publication environment and AUR host key must be in place
  first.
- **Standalone `.deb` and `.rpm` assets** are unrehearsed and are not a
  supported channel. Clean-system install, upgrade, and uninstall evidence is
  still required.
- **Scoop and winget** require a green Windows MSVC release archive before
  their generated manifests can be enabled.
- **Hosted apt/rpm repositories** require an owner for hosting, repository
  metadata, and signing-key custody. The current `.deb` and `.rpm` assets do
  not provide automatic updates.
- **crates.io / plain `cargo install` / `cargo binstall`** require a deliberate
  workspace publication decision.

### crates.io detail

`crates/thegn-host` is `publish = false` and the workspace uses path
dependencies, so the crates cannot be published to crates.io as-is. Enabling
`cargo install thegn` / `cargo binstall thegn` is a post-alpha task: it requires
publishing the workspace's library crates (thegn-core, thegn-svc, tg-kit) with real version requirements, then flipping thegn-host to
`publish = true`. The `[package.metadata.binstall]` block in
`crates/thegn-host/Cargo.toml` is already staged to point at the release assets
for when that happens.
