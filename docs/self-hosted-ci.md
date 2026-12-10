# Self-hosted CI on ageless-studio

The CI workflow is the source of truth for triggers, jobs, and runner labels.
Linux jobs default to GitHub-hosted `ubuntu-latest`. Self-hosted runners are an
explicit opt-in through `CI_RUNS_ON` plus the dispatch, ref, SHA, approved
actor, readiness, and protected-environment gates documented below. The macOS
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

Keep Linux jobs on GitHub-hosted runners unless the self-hosted host is isolated
from administrator credentials and unrelated workloads, and its credentials
and caches are isolated or disposable between untrusted jobs. Require approval
for **all outside contributors** in Settings → Actions. Approval is a human
gate; it does not isolate a runner or make approved code safe. If these
prerequisites cannot be met, do not opt in. Do not infer a narrower trust
policy from repository visibility or collaborator status.

## One-time setup

The runner setup script is in `scripts/ci/ageless-runner-setup.sh`. Run it on
ageless-studio as an operator account, never as root or `thegn-ci`. Setup
creates a dedicated system account named `thegn-ci`, with no login shell and no
sudo access. Repository-controlled jobs run as per-job systemd `DynamicUser`
identities. The root-owned broker still reads the registration token and
controls transient units, so its host privilege boundary requires operator
review. On NixOS, add the declaration printed by the script to
`configuration.nix` and rebuild. NixOS generates `/etc/systemd/system`, so the
script prints the declarative user/group module and refuses to install units
there.

Place a repository administration PAT in `/etc/thegn-ci/registration.token`
with owner `root:root` and mode `0600`, or provide `GH_PAT` once in the setup
environment. The script writes that environment value directly to the
root-only token file and removes it from its environment. The operator's `gh`
login is not used, and the token is never stored in the runner account or
passed to a job. `NIX_GITHUB_TOKEN` is optional: all flake inputs are public, so
no token is needed. Keep it unset because setup refuses it and it is not written
to a runner `nix.conf`. CI does not pass `NIX_GITHUB_TOKEN` to workflow code on
hosted or self-hosted runners; handle a rate-limit failure without exposing a
PAT to repository-controlled jobs.

To enter the token without putting it in shell history, run:

```sh
sudo install -d -m 0700 -o root -g root /etc/thegn-ci
read -rsp 'GitHub administration PAT: ' registration_token; printf '\n'
printf '%s' "$registration_token" | sudo install -m 0600 -o root -g root /dev/stdin /etc/thegn-ci/registration.token
unset registration_token
bash scripts/ci/ageless-runner-setup.sh
```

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

The root-owned systemd template starts a broker loop for each runner. The loop
obtains one JIT configuration and passes it to a transient systemd unit through
`LoadCredential`; the value is not placed in the unit's argv or environment.
Each job runs as a fresh `DynamicUser` in a disposable runtime directory with a
synthetic HOME, minimal PATH, read-only runner source, hidden host homes and
Thegn control paths, and a read-only host filesystem except for its runtime
directory. The unit has a runtime limit and cgroup-wide termination. On the
next loop iteration the runner source is recreated from the authenticated
archive, and systemd discards the prior runtime directory.

The Nix store remains shared but is read-only inside the job. There is no
shared writable Cargo registry or sccache, and no cache bin directory on PATH.
Setup runs `systemd-analyze verify` against the isolation properties before
installing services. This checks the host's unit syntax support, not kernel
enforcement or the behavior of the host's Nix daemon and configuration.

Keep protected jobs secretless until a task-bound short-lived credential
broker exists. Shared caches are not enabled for self-hosted jobs; authenticated
cache inputs and independent artifact validation remain open. The fixture
`test/fixtures/ci-runner/isolation-canary.sh` checks host visibility and
cross-job HOME cleanup, but it must still run on ageless-studio in consecutive
jobs on the same runner slot. Until that evidence and credential/cache review
are recorded, keep `CI_RUNNER_ISOLATION_READY` unset.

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

Two isolation gaps remain open: all concurrent jobs use the same `thegn-ci`
UID, so one job may inspect or modify another job's processes and files; and
the account has no cron/at denial configured, so persistence through `crontab`
or `at` has not been closed. Do not treat the shared runner as suitable for
untrusted jobs until both are addressed.

## Verify runners

```sh
# GitHub: Settings → Actions → Runners
gh api repos/blakeashleyjr/thegn/actions/runners --jq '.runners[]|{name,status}'

# On the host
systemctl list-units 'thegn-ci-runner@*.service' --no-pager
journalctl -u 'thegn-ci-runner@*.service' -f
```

Pull requests run the lean CI jobs; heavy jobs also run nightly and by manual
dispatch. CI does not run on push events. Start a manual run explicitly with
`gh workflow run ci.yml --ref <branch>`. The optional
`e2e`, `macos`, `windows`, and `windows-artifact-smoke` jobs require
`-f extras=true`; they are disabled by default. Check `.github/workflows/ci.yml`
for the current job list and gates.

## Runner selection

The workflow applies this runner gate to each variable-selected Linux job:

```yaml
runs-on: ${{ fromJSON((github.event_name == 'workflow_dispatch' && github.repository == 'blakeashleyjr/thegn' && github.workflow_ref == 'blakeashleyjr/thegn/.github/workflows/ci.yml@refs/heads/main' && github.ref == 'refs/heads/main' && github.workflow_sha == github.sha && vars.CI_RUNNER_ISOLATION_READY == 'true' && vars.CI_RUNNER_APPROVED_ACTOR != '' && github.actor == vars.CI_RUNNER_APPROVED_ACTOR && github.triggering_actor == vars.CI_RUNNER_APPROVED_ACTOR && vars.CI_RUNS_ON) || '["ubuntu-latest"]') }}
environment: ${{ github.event_name == 'workflow_dispatch' && github.repository == 'blakeashleyjr/thegn' && github.workflow_ref == 'blakeashleyjr/thegn/.github/workflows/ci.yml@refs/heads/main' && github.ref == 'refs/heads/main' && github.workflow_sha == github.sha && vars.CI_RUNNER_ISOLATION_READY == 'true' && vars.CI_RUNNER_APPROVED_ACTOR != '' && github.actor == vars.CI_RUNNER_APPROVED_ACTOR && github.triggering_actor == vars.CI_RUNNER_APPROVED_ACTOR && 'self-hosted-ci' || 'github-hosted-ci' }}
```

### Opt in to self-hosted Linux runners

Only after the security prerequisites above are met, configure the trusted
actor and approval gates, then set the runner labels:

```sh
gh variable set CI_RUNNER_APPROVED_ACTOR --body <account>
gh variable set CI_RUNNER_ISOLATION_READY --body true
gh variable set CI_RUNS_ON --body '["self-hosted", "ageless"]'
```

Every selected Linux job also uses the `self-hosted-ci` environment. Configure
it with required trusted reviewers and a deployment branch rule limited to
`main`. Pull requests, `pull_request_target`, `workflow_call`, forks, schedules,
non-main refs, SHA mismatches, unapproved actors, and reruns by another actor
select GitHub-hosted `ubuntu-latest`. Regression tests model these cases in
`packaging/tests/test_ci_runner_policy.py`. CI jobs do not pass
`NIX_GITHUB_TOKEN` to the setup action on any runner.

### Roll back to the GitHub-hosted default

To remove the override and restore `ubuntu-latest`, run:

```sh
gh variable delete CI_RUNS_ON
```

Inspect the current setting; the fallback shown for an unset variable is the
actual workflow default:

```sh
gh variable get CI_RUNS_ON 2>/dev/null || echo "(unset → GitHub-hosted ubuntu-latest)"
```

The `macos-15` and `windows-latest` jobs do not use `CI_RUNS_ON`.

## Host operations

```sh
# Restart a root-owned runner loop; its next iteration starts a fresh JIT job
sudo systemctl restart thegn-ci-runner@1.service

# Refresh the runner payload and loop configuration
bash scripts/ci/ageless-runner-setup.sh

# Inspect the shared Nix store
nix-collect-garbage -d

# Remove runner loops, their root-only token, and runner data
bash scripts/ci/ageless-runner-uninstall.sh

# Also remove the dedicated account (not available for a NixOS-declared user)
REMOVE_USER=1 bash scripts/ci/ageless-runner-uninstall.sh
```

The uninstaller handles the hardened ephemeral layout. For a legacy persistent
installation, use the manual `svc.sh` and `config.sh remove` steps above before
removing its old runner directory and drop-in.

Self-hosted jobs queue while the runner loop is offline; see the rollback
section above to restore GitHub-hosted Linux runners.
