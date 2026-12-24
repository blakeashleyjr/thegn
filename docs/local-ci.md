# Running CI locally

Two ways to reproduce the server-side gate on your machine.

## Fast path — `just` (recommended)

Each CI job in `.github/workflows/ci.yml` runs exactly one thing:
`nix develop --command just <stage>`. So the quickest way to run "the CI
checks" is to run those same recipes in your dev shell — no container, no nix
reinstall:

```sh
nix develop            # or: direnv allow (the dev shell is on PATH)
just quick [crate]     # cheap scoped iteration check
cargo nextest run -p <crate> <filter>  # only the tests you are touching
# …or a deliberate stage for diagnosis or a final/pre-push/PR gate:
just lint
just test
just smoke
just ci                # the CI gate; use just ci-local when e2e is intended
```

The scoped commands are the day-to-day loop. Individual heavy stages are useful
for deliberate diagnosis or the pre-push/PR boundary, but are not per-edit
commands. A green `just ci` locally covers the non-e2e CI gate (modulo
runner-only infrastructure — see below); `just ci-local` adds the local e2e
gate. Follow the dev-loop policy in `DEVELOPMENT.md` and run the full gates once at
the appropriate boundary.

## Checkout hooks and linked worktrees

The dev shell exposes the generated config as `THEGN_PRE_COMMIT_CONFIG` but
never writes into `.git/hooks`. Copy it into the checkout so the persistent
prek shim does not point into a collectable Nix store path, install the
checkout-relative guard first, then install the generated gates:

```sh
cp "$THEGN_PRE_COMMIT_CONFIG" .pre-commit-config.yaml
test ! -e .git/hooks/pre-push || { echo "review existing pre-push hook first" >&2; exit 1; }
test ! -e .git/hooks/pre-push.legacy || { echo "review existing pre-push.legacy first" >&2; exit 1; }
cat > .git/hooks/pre-push <<'EOF'
#!/bin/sh
# thegn THE-3201 pre-push guard
exec python3 nix/pre-push-merge-base-guard.py
EOF
chmod +x .git/hooks/pre-push
prek install -c "$PWD/.pre-commit-config.yaml" --hook-type pre-commit --hook-type pre-merge-commit --hook-type pre-push
```

`prek install` migrates this direct guard to `pre-push.legacy`, which runs with
Git's complete update stream before prek selects refs for configured gates.
For a prior setup, remove `.git/hooks/pre-push.legacy` only after confirming it
contains exactly the three lines above; preserve every other legacy hook and
review existing direct hooks before composing them with the guard. The shell
does not install the guard or write into `.git/hooks`. It does not install a
`post-checkout` hook or run a healer after checkout/worktree
creation. Git checkout and `git worktree
add` therefore do not execute files selected by the branch being entered.
The pre-push hook runs workspace clippy (the same pass as `just lint`: all
targets, `-D warnings`), tests, and smoke checks for any Git remote. Its successful notice hook may have its output suppressed by prek,
so the notice is not guaranteed to appear before those checks begin.

`PREK_ALLOW_NO_CONFIG=1` remains an optional local-development compatibility
setting for a missing generated config; it is not a test waiver or a security
boundary. Review a linked worktree before explicitly configuring its local
prek hooks. CI and explicit merge gates are the authoritative enforcement
path.

On shell entry, immutable trusted detector code performs a bounded, read-only
check for the exact known legacy `post-checkout` bytes. It accepts only the
canonical checkout's ordinary `.git/hooks` directory, optionally when local
`core.hooksPath` resolves exactly to that same directory; custom/global/shared
paths and symlinks/special files are reported and untouched. If the exact
legacy file is found, remove it manually
after reviewing it (for example, after confirming the reported digest and
running `rm -- .git/hooks/post-checkout` from that canonical checkout). The
detector never performs that deletion, and unknown files must remain untouched.

`just heal-git` is still available as an explicit developer repair command for
a wedged shared Git config. It executes the checked-out shell utility only by
deliberate invocation and is not generation-fenced or race-safe; it is not a
checkout-hook security boundary. That shared-config repair is tracked by
THE-371.

## Docker compatibility shim

Entering the dev shell may create the persistent symlink
`~/.docker/docker.sock` when `DOCKER_HOST` is unset, the Podman socket is
available, and that path does not already exist. The shim never replaces an
existing socket, file, directory, or symlink, and it does not remove other
links. Set `DOCKER_HOST` explicitly to opt out of this compatibility path.

To recover, remove the link only after confirming it points to the Podman
socket:

```sh
if [ "$(readlink "$HOME/.docker/docker.sock")" = "$XDG_RUNTIME_DIR/podman/podman.sock" ]; then
  rm -- "$HOME/.docker/docker.sock"
fi
```

## Faithful path — `act`

[`act`](https://github.com/nektos/act) runs the actual GitHub Actions workflow
in a container. Use it to debug the **workflow itself** — the `ci-setup`
composite action, job matrix, event triggers, secrets wiring — not to run the
checks day-to-day. It is heavy: every job installs nix in the container and
cold-builds from scratch.

### One-time setup

1. `act` ships in the dev shell — enter it (`nix develop` / `direnv allow`).
2. Start a container engine: Docker, or podman with the socket exported —
   `export DOCKER_HOST="unix://$XDG_RUNTIME_DIR/podman/podman.sock"`.
3. No secrets file is needed. All current flake inputs are public. The guard
   masks act's implicit `.secrets` discovery; do not store credentials in a
   repository secrets file.

### Run

```sh
just act-list           # list ci.yml jobs for pull_request
just act-job name=lint  # held until independent admission is available
just act                # held until independent admission is available
just act-clean          # remove containers if one wedges
```

`act-list` names `.github/workflows/ci.yml` and the supported `pull_request`
event explicitly. The execution recipes use the same workflow and event, but
the guard currently refuses before invoking act. This fail-closed hold is
intentional: a repository-local `.actrc` digest cannot approve itself, and the
checkout has no independent local-act OCI admission record from THE-413.
THE-413 currently authenticates downloaded bootstrap artifacts; it does not
admit this OCI image or verify workflow-defined job images.

Execution also remains held because no trusted launcher verifies an approved
immutable workflow and local-action snapshot, the selected job's need for a
credential, and that credential's permission class before running the admitted
snapshot. A clean HEAD is not approval. The guard's historical checks for a
null-device `.secrets`, explicit token name, cache flags, and `--rm` do not
contain act's `.env` and `gh auth token` fallback, host engine socket, default
action cache, local cache server, or shared `act-toolcache` volume. The engine
can access host state through its socket, and workflow code runs in a mutable
third-party container. There is no run-scoped cleanup or quarantine for
failure or interruption. Until a trusted launcher supplies all of those
boundaries, use the fast path above for local validation and do not invoke act
with credentials. `act-clean` only removes containers matching act's name
filter; it does not clean cache, tool-cache, engine, or workspace state.

### Caveats

- **Slow.** Each disposable run installs nix and cold-builds the whole
  workspace + nix closure; a cold `nix-build` job can still take the better
  part of an hour.
- **Disk.** The images + `/nix` store are large; keep several GB free.
- **nix-in-container.** The DeterminateSystems installer runs without systemd
  inside the act container; if a job fails during nix install rather than during
  the build, that is an act/container-environment issue, not a repo bug — fall
  back to the fast path (`just <stage>`) for the actual check.
- **Not everything is wired for act.** Opt-in jobs (`e2e`, `macos`,
  `update-baselines`) gate on commit-message markers / `macos-15` runners and
  won't run meaningfully under act.

If you only want to know "will the gate pass?", use the fast path.

## Optional local-runner recipes

Local workflow runners are configured tools, not `CiProvider` implementations:
they have different event, credential, job-identity, and log semantics. If a
repository needs one, add it under `[[tools]]` and invoke it as a reproduction
helper; keep forge-backed CI inspection on the normal provider path.

- `act` reproduces GitHub Actions locally; the commands above use the checked-in
  workflow anonymously by default. Credentialed debugging requires an explicit
  per-invocation `NIX_GITHUB_TOKEN`. Reuse is refused so each run is disposable.
- `gama` can be added as a configured command for a repository's local workflow
  reproduction.
- `wrkflw` can be added as a configured command for a repository-specific local
  workflow reproduction.

These tools do not populate the bounded CI log cache or change provider
selection. Treat their output as local diagnostics and use `thegn ci logs` for
the redacted forge-backed evidence used by the Work-tab drill and PR handoff.
