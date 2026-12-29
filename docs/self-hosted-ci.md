# Self-hosted CI on ageless-studio

The CI workflow is the source of truth for triggers, jobs, and runner labels.
Linux jobs default to GitHub-hosted `ubuntu-latest`. This workflow has
dispatch, ref, SHA, approved actor, readiness, and protected-environment gates
for self-hosted selection. Runner registration is separately disabled by
setup until GitHub runner-group access is independently restricted to the
approved workflow and ref. The macOS
job uses GitHub-hosted `macos-15`; Windows jobs use `windows-latest`.

## Security prerequisites

Assume the repository is public and all repository content, build scripts, and
dependencies are hostile. Fork pull requests run the lean CI jobs on
GitHub-hosted runners with a read-only token and no secrets; heavy jobs run on
nightly or dispatch. Self-hosted selection requires the canonical workflow on
`main` and the run ref on `main`, with matching workflow and run SHAs. A
repository variable names one approved dispatch actor, and reruns must be
initiated by that same actor. An environment named `self-hosted-ci` must require
review from a trusted owner. This closes arbitrary branch selection through
manual dispatch; it does not make code on `main` safe. A
persistent self-hosted runner gives that code access to its host account and
may let it poison `/nix/store`, sccache, `CARGO_HOME`, and the runner's `_work`
directory for later jobs.

Keep Linux jobs on GitHub-hosted runners. The workflow gate only affects jobs
in this workflow; other repository workflows may target a registered runner
if GitHub runner-group access permits it. Setup therefore completes preflight
and stops before installing or enabling broker services. Do not register a
runner unless its credentials and caches are isolated or disposable between
untrusted jobs. Require approval
for **all outside contributors** in Settings → Actions. Approval is a human
gate; it does not isolate a runner or make approved code safe. If these
prerequisites cannot be met, do not opt in. Do not infer a narrower trust
policy from repository visibility or collaborator status.

## One-time setup

The runner setup script is in `scripts/ci/ageless-runner-setup.sh`. Run it on
ageless-studio as an operator account, never as root or `thegn-ci`. Setup
validates the dedicated `thegn-ci` account policy, but safe mode does not
create the account or install services. The current broker template still
runs as root and reads the repository administration token; it is not approved
for deployment. On NixOS, add the declaration printed by the script to
`configuration.nix` and rebuild. NixOS generates `/etc/systemd/system`, so the
script prints the declarative user/group module and refuses to install units
there.

Do not provision a repository administration PAT or run the legacy token
installation procedure. The current root broker design keeps long-lived
registration authority on the host and is blocked pending a dedicated broker
identity and short-lived registration authority. `NIX_GITHUB_TOKEN` is
optional and unneeded because the flake inputs are public. CI does not pass
`NIX_GITHUB_TOKEN` to workflow code on hosted or self-hosted runners.

Setup refuses an unsafe runner account when it is the operator or root, belongs
to `sudo`, `wheel`, `admin`, `docker`, `podman`, `libvirt`, `kvm`, or `lxd`, has
sudo rights or an uncheckable sudo policy, has an interactive shell, or has
GitHub, SSH, GPG, Git, Docker, or Nix access-token credentials in its HOME.
Remove the credentials or group membership, remove sudo grants, and set the
shell to `/usr/sbin/nologin` before retrying.
It also refuses to proceed while legacy `actions.runner.*` systemd units or
`$HOME/actions-runners` from the persistent runner layout remain. Stop and
uninstall each old service with its runner directory's `sudo ./svc.sh stop`
and `sudo ./svc.sh uninstall`, remove its systemd drop-in, then deregister it
with `./config.sh remove --token <remove-token>` before retrying setup.

The old root-owned loop obtains a one-use JIT configuration and passes it to a
transient systemd unit through `LoadCredential`. The JIT value stays out of the
`systemd-run` command line and environment, but the runner launcher receives
the value in its own argv through `run.sh --jitconfig`. That invocation remains
part of the host execution boundary. Setup no longer installs or starts this
loop.

The old job unit exposed the shared Nix store read-only, but did not hide the
host Nix daemon socket. A client could ask that daemon to realize paths in the
shared store outside the job cgroup. Setup now masks that socket in the
rendered job policy and requires strict `systemd-analyze` verification plus a
credential-free launch probe. It still does not provide a disposable Nix
store/builder, a per-job bounded workspace, or proof that host systemd enforces
the properties. These gaps keep registration disabled.

Keep protected jobs secretless until task-bound issuance checks event, actor,
repository, ref, workflow SHA, and environment protection. Shared caches are
not enabled for self-hosted jobs; authenticated cache inputs and independent
artifact validation remain open. The current canary checks assumed paths and
HOME cleanup, but is not evidence until trusted positive controls prove the
host sentinels exist, a host-side verifier records descendant termination and
workspace/executable disposal after cancellation, timeout, failure, and
restart, and a trusted artifact is compared independently. Ageless-studio
execution and receipts are pending operator action. Keep
`CI_RUNNER_ISOLATION_READY` unset.

## Bootstrap artifacts are authenticated before execution

Setup executes no artifact it has not authenticated. The Nix multi-user daemon
comes from the exact Determinate Nix installer v3.24.2 Linux x86_64 release
asset; the Actions runner comes from the pinned
`actions-runner-linux-x64-2.338.2.tar.gz` release asset, not from
`releases/latest`. The version, exact byte size, SHA-256, and byte/time caps for
both live in `scripts/ci/ageless-runner-setup.sh` as reviewed data, shared with
`setup-macos.sh` through `scripts/lib/bootstrap-artifacts.sh`.

Each artifact is downloaded into a private staging directory over HTTPS with a
connect timeout, a stalled-transfer abort, a total time budget, and a hard byte
cap. Redirects are limited to HTTPS and their final origin must be an approved
GitHub release host, so a redirect cannot silently move the transfer elsewhere.
The pinned digest, not the host, decides what may execute: downloaded bytes are
checked against the reviewed size and SHA-256 before they run or are promoted
into a root-owned path. A runner archive already on disk is re-authenticated on
every run, so existence never substitutes for integrity. Before extraction, the
archive's member list is validated: paths must stay inside the tree, symlinks
must not escape it, and hardlinks, device nodes, duplicate destinations, empty
or malformed archives, and oversized expansions are refused.

The bare (no-Nix) macOS path in `setup-macos.sh` authenticates rustup the same
way: the pinned `rustup-init` 1.29.3 binary for the host architecture from
`static.rust-lang.org`, verified by size and SHA-256, then run. It no longer
pipes a remote shell script into `sh`, so the executable that runs cannot
change between review and use.

## Refresh a pinned bootstrap artifact

Pins are reviewed repository data, never fetched at run time. To move one:

1. Choose the exact release tag or tool version; never use a mutable
   `latest` endpoint.
2. Download the asset, record its byte size, and record its SHA-256. Cross-check
   the digest against a second source when the publisher provides one (for
   rustup, the official `rustup-init.sha256` next to the binary). The pins in
   this repository come from the GitHub release asset `digest` for the pinned
   tag (Determinate Nix installer, `actions/runner`) and from
   `https://static.rust-lang.org/rustup/archive/<version>/<target>/rustup-init.sha256`
   (rustup).
3. Update the version, size, digest, and any new byte/time cap together in one
   reviewed commit, so a partially refreshed pin can never validate.
4. If the artifact legitimately moves to a new origin host, extend the
   `GITHUB_RELEASE_HOSTS` / `RUSTUP_INIT_HOSTS` allowlist in the same commit.
5. Run `just test-bootstrap`, which exercises the pins, the origin allowlist,
   archive validation, and every refusal without touching the network or sudo.

Further host gaps remain open: the broker loops run as root, cron and `at`
persistence controls have not been verified, workspace storage has no per-job
quota, and the broker still holds long-lived registration authority. Jobs use
per-unit `DynamicUser` identities, but cross-job cleanup and isolation still
need host evidence. Setup refuses to register or enable runners until these
platform and host boundaries have independent evidence.

## Verify runners

```sh
# GitHub: Settings → Actions → Runners
gh api repos/blakeashleyjr/thegn/actions/runners --jq '.runners[]|{name,status}'

# On the host
systemctl list-units 'thegn-ci-runner@*.service' --no-pager
journalctl -u 'thegn-ci-runner@*.service' -f
```

Pull requests run the lean CI jobs; heavy jobs also run nightly and by manual
dispatch. A `push` to `main` runs the lean jobs (fmt, lint, test, smoke) on
GitHub-hosted runners. Start a manual run explicitly with
`gh workflow run ci.yml --ref <branch>`. The optional
`release-smoke-linux`, `e2e`, `macos`, `windows`, and
`windows-artifact-smoke` jobs require `-f extras=true`; they are disabled by default. The `perf-flood` input-latency
budget runs nightly and on a manual run with `-f extras=true`. Check
`.github/workflows/ci.yml` for the current job list and gates.

## Runner selection

The workflow applies this runner gate to each variable-selected Linux job:

```yaml
runs-on: ${{ fromJSON((github.event_name == 'workflow_dispatch' && github.repository == 'blakeashleyjr/thegn' && github.workflow_ref == 'blakeashleyjr/thegn/.github/workflows/ci.yml@refs/heads/main' && github.ref == 'refs/heads/main' && github.workflow_sha == github.sha && vars.CI_RUNNER_ISOLATION_READY == 'true' && vars.CI_RUNNER_APPROVED_ACTOR != '' && github.actor == vars.CI_RUNNER_APPROVED_ACTOR && github.triggering_actor == vars.CI_RUNNER_APPROVED_ACTOR && vars.CI_RUNS_ON) || '["ubuntu-latest"]') }}
environment: ${{ github.event_name == 'workflow_dispatch' && github.repository == 'blakeashleyjr/thegn' && github.workflow_ref == 'blakeashleyjr/thegn/.github/workflows/ci.yml@refs/heads/main' && github.ref == 'refs/heads/main' && github.workflow_sha == github.sha && vars.CI_RUNNER_ISOLATION_READY == 'true' && vars.CI_RUNNER_APPROVED_ACTOR != '' && github.actor == vars.CI_RUNNER_APPROVED_ACTOR && github.triggering_actor == vars.CI_RUNNER_APPROVED_ACTOR && 'self-hosted-ci' || 'github-hosted-ci' }}
```

### Opt in to self-hosted Linux runners

Do not opt in yet. Setup refuses registration even when
`RUNNER_REGISTRATION_ENABLED=1`, because this repository cannot verify the
GitHub runner-group workflow allowlist. Before any future opt-in, an operator
must restrict runner-group access to the approved workflow and ref and
independently verify that server-side policy. Workflow variables do not enforce
that restriction.

After every host and platform acceptance item is complete, configure the
trusted actor and approval gates, then set the runner labels:

```sh
gh variable set CI_RUNNER_APPROVED_ACTOR --body <account>
gh variable set CI_RUNNER_ISOLATION_READY --body true
gh variable set CI_RUNS_ON --body '["self-hosted", "ageless"]'
```

Do not set `CI_RUNNER_ISOLATION_READY` while acceptance evidence is pending.
Every selected Linux job also uses the `self-hosted-ci` environment. Configure
it with required trusted reviewers and a deployment branch rule limited to
`main`. Pull requests, `pull_request_target`, `workflow_call`, forks, schedules,
non-main refs, SHA mismatches, unapproved actors, and reruns by another actor
select GitHub-hosted `ubuntu-latest`. Regression tests model these cases in
`packaging/tests/test_ci_runner_policy.py`. CI jobs do not pass
`NIX_GITHUB_TOKEN` to the setup action on any runner.

### Roll back to the GitHub-hosted default

To roll back selection and registration, stop and disable every
`thegn-ci-runner@*.service`, deregister existing runners, and restrict the
GitHub runner group to no workflows. Then remove the selection settings to
restore `ubuntu-latest`:

```sh
gh variable delete CI_RUNS_ON
gh variable delete CI_RUNNER_ISOLATION_READY
gh variable delete CI_RUNNER_APPROVED_ACTOR
```

Inspect the current setting; the fallback shown for an unset variable is the
actual workflow default:

```sh
gh variable get CI_RUNS_ON 2>/dev/null || echo "(unset → GitHub-hosted ubuntu-latest)"
```

The `macos-15` and `windows-latest` jobs do not use `CI_RUNS_ON`.

## Host operations

```sh
# Inspect whether any legacy/current runner loop is still active
systemctl list-units 'thegn-ci-runner@*.service' --all --no-pager
gh api repos/blakeashleyjr/thegn/actions/runners --jq '.runners[]|{name,status}'

# Remove runner loops, their root-only token, and runner data
bash scripts/ci/ageless-runner-uninstall.sh

# Also remove the dedicated account (not available for a NixOS-declared user)
REMOVE_USER=1 bash scripts/ci/ageless-runner-uninstall.sh
```

Keep all runner loops stopped and deregistered. The setup script only performs
preflight and refuses to install services until the remaining platform gates
have been verified.

Self-hosted jobs queue while the runner loop is offline; see the rollback
section above to restore GitHub-hosted Linux runners.
