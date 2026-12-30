# THE-4611 fix pass handoff

Prior lane commit: `50a134af4c39281d2827863b0b4509e5f6c0ce70` (`fix(server-image): run the whole server runbook as the server user`). This fix pass remains uncommitted by lane instruction.

The per-worktree state directory for this issue is `/home/blake/.local/state/thegn/worktrees/e34d500a1e36bcb873b0cbd12ba6c73296eb003d32c95634868e58e5c8dcfc73/pipeline/THE-4611/`, assuming the default `XDG_STATE_HOME`. It could not be created because the session may only write inside the worktree. This checked-in handoff is the fallback. The path was derived from `issue_handoff_dir` in `scripts/delivery_state.py`, because running that script needed approval.

## Decisions and changes

- `docs/nix-packages.md`: readiness is `thegn-admin session list --json` on every host. `/health` and `/ready` are checked only when `serve.health_bind` is set. The upgrade steps say the same.
- `test/server-image-smoke.sh`: the fresh-volume container has no `--bind` override, so the runbook's `serve.bind` takes effect. After the restart, the logged endpoint and the pairing URL must both be `127.0.0.1:5380`.
- `test/server-image-smoke.sh`: `env test` runs without `SPRITES_TOKEN`, must fail, and must name the unresolved `env:SPRITES_TOKEN`. It sends no request to Sprites. `THEGN_LOG=error` is needed because `main` otherwise prints only a generic message.

## Evidence

Verified on the prior commit with a stand-in binary (reported in that commit's message, not repeated in this pass):

- The image was built from `nix/thegn-server-image.nix` with a stand-in `thegn` script, and the runbook section of the smoke passed against it under Docker with podman calls mapped to docker.
- `thegn-admin-shell` behaved for root and uid 1000 callers, a TTY, a script on stdin, argument quoting and exit status.
- This shows that the wrappers and the ownership check work. It shows nothing about real `thegn` behavior.

Checked by reading source only, in this pass:

- The endpoint log line, the pairing URL shape, the `env test` diagnostic and its redaction, and `session list` failing without starting a daemon.

Not run in this pass:

- `bash -n`, `shellcheck`, `prettier --check` and the lint ratchets. Each needed an approval this session could not get.

## Open work

- Run the full `test/server-image-smoke.sh` with the real image and podman. It has never run with the changes from either pass. This is the outstanding acceptance evidence.
- Run the four checks listed above.
