# THE-3199 — GUI reference merge (handoff)

Branch `tg/inv-gui-integ`. It starts at `cf3435a3d2` (`tg/native-client-parity`)
and merges `origin/main` at `2d78f3cefc` (alpha.160 plus one test fix). The merge
commit is `6a98835a57`, with two parents: `cf3435a3d2` (parity) and `2d78f3cefc`
(main). Follow-up fixes are ordinary commits on top. Nothing was rebased or
squashed, and nothing went to `main` or GitHub.

## Burn-down

```
$ git diff --shortstat origin/main HEAD   # origin/main = 2d78f3cefc
 1213 files changed, 275246 insertions(+), 8042 deletions(-)
```

Most of this is the parity programme itself: `gui/`, the four portable crates
(`thegn-proto`, `thegn-ui-core`, `thegn-term`, `thegn-client`), the regenerated
`docs/api/control-v1.json`, and the ratchet lists. The cloud slices carve it
down from here.

## How the conflicts were resolved

The 53 conflicts were resolved by the issue's rules:

- Main's side: root `Cargo.toml` versions, `Cargo.lock` (cargo then added
  parity's packages), `.github/`, the `thegn-jobs` member, and `db.rs`
  numbering.
- Parity's two migrations were renumbered v119/v120 → **v125/v126** in
  `db_control.rs`. They run after `migrate_v124`, and `SCHEMA_VERSION = 126`.
- Main's verb additions were ported by hand into `thegn-proto/src/control.rs`
  (core keeps re-exports): SearchSessions, LayoutRead/LayoutWrite, AgentRun,
  ZonesList/ZoneAssign.
- Main's `theme/style.rs` was ported into `thegn-proto/src/theme/style.rs`.
  Main's `StyleToken` is renamed `SemanticToken` there, because parity already
  owns `PaletteSlot` and the `StyleToken` name.
- Usage and weather follow parity's architecture (daemon view topics and
  client prefs). Where main extended the old host poll, those extensions were
  dropped; see Deviations.

`rerere` could not be persisted. The sandbox makes `.git/config` and
`.git/rr-cache` read-only, so every merge command ran with
`git -c rerere.enabled=true`, and its preimage writes failed. Nothing was
recorded.

## Files that needed a compile fix after a clean text merge

These files merged as text without conflict markers but did not compile.
Some were fixed inside the merge commit and the rest in follow-up commits.

Inside the merge commit `6a98835a57`:

| File | Fix |
|---|---|
| `crates/thegn-proto/src/control.rs` | port main's verb diff (core's copy is a re-export) |
| `crates/thegn-proto/src/control_dto.rs` | `AgentLaunch.backend` (main) |
| `crates/thegn-proto/src/theme.rs`, `theme/style.rs` | `mod style`; drop duplicate `PaletteSlot`; `StyleToken` → `SemanticToken` |
| `crates/thegn-proto/src/terminal_text.rs` (moved from core), `lib.rs` | `thegn-term` needs it and may not depend on core |
| `crates/thegn-core/src/lib.rs` | re-export `term_snapshot`, `termcaps`, `terminal_text` from proto |
| `crates/thegn-core/src/db_control.rs` | migrations renumbered to v125/v126 |
| `crates/thegn-term/Cargo.toml`, `src/emulator.rs` | depend on proto; neutral `CursorStyle` in place of termwiz; safe titles |
| `crates/thegn-host/src/lib.rs` | `pub use thegn_term::emulator` (main used `#[path]`) |
| `crates/thegn-host/src/wire.rs`, `run.rs` | `termwiz_cursor_shape` adapter |
| `crates/thegn-host/src/cmd/wt.rs` | `rm_core` keeps parity's control path and main's body |
| `crates/thegn-host/src/cmd/session_fork.rs`, `crates/thegn-svc/src/control/grpc.rs` | `WorktreeCreateReq.env_name` |
| `crates/thegn-svc/src/control/mod.rs`, `http.rs` | main's search and tombstone DTOs; layout release on detach |

In follow-up commits:

| File | Fix |
|---|---|
| `crates/thegn-proto/Cargo.toml`, `src/view.rs` | schemars 1.2 (`TopicId` impl); usage fields (`fetched_at`, `observed_at`, `stale`, `reason`) |
| `crates/thegn-core/src/db.rs` | read-only constructor needs `_live` |
| `crates/thegn-core/src/usage_wire.rs`, `usage_wire_tests.rs` | map main's new `AccountUsage` fields and reasons |
| `crates/thegn-host/src/actions.rs` | drop main's host usage-poll tests (parity removed the poll) |
| `crates/thegn-host/src/cmd/mcp.rs` | `WorktreeCreateReq { base, template }` |
| `crates/thegn-host/src/daemon/{cr2_rows,native_rows,search_rows}.rs` | sha2 0.11: `hex_lower` in place of `{:x}` |
| `crates/thegn-host/src/daemon/in_process.rs` | main's layout state fields |
| `crates/thegn-host/src/daemon/launch_catalog.rs` | `backends` |
| `crates/thegn-host/src/daemon/pipeline_retry.rs` | `Option<i32>` exit code |
| `crates/thegn-host/src/daemon/producers/queues.rs` | imports; main's pickup test dropped |
| `crates/thegn-host/src/daemon/service.rs` | draft hold on sequenced input; `backend`; `layout_admin` → `is_local_owner()` |
| `crates/thegn-host/src/daemon/session.rs` | `on_attach` principal argument |
| `crates/thegn-host/src/handlers/sidebar_persist.rs`, `crates/thegn-ui-core/src/prefs/sidebar.rs` | `finished_cleared` moves into client prefs |
| `crates/thegn-host/src/hydrate_schedule.rs` | drop the proxy-budget poll test |
| `crates/thegn-host/src/panel_util.rs` | trait import |
| `crates/thegn-host/src/recorder.rs` | duplicate `finish`; tests use `create_in` |
| `crates/thegn-host/src/run.rs` | `apply_usage` arguments; consent closure |
| `crates/thegn-host/src/cmd/wt.rs`, `crates/thegn-host/src/lead/mod.rs` | clippy (`too_many_arguments` allow; `nonminimal_bool`) |
| `crates/thegn-svc/src/control/idempotency_http.rs` | sort keys before fingerprinting (main enables serde_json `preserve_order`) |
| `crates/thegn-svc/src/control/http.rs` | clean-tree precondition reads the inner error (main sanitized `Internal`) |
| `crates/thegn-client/src/tests.rs` | compare the resize frame as JSON (`preserve_order`) |
| `crates/thegn-proto/src/api_rule_ratchet_tests.rs` | scan main's `shared_layout.rs` DTOs |
| `crates/thegn-core/src/plugin_api.rs` | scopes doc text matches main's wire snapshot |
| `gui/thegn-gui/src/app/input.rs:204` | macOS E0615: `self.surfaces.prefs.option_as_meta` |
| `gui/Cargo.lock` | relock for proto's schemars 1.2 |

## Ratchet recounts

The six shrink-only lists exist only on parity, so main's files had never been
checked against them. The recount used
`RATCHET_UPDATE=1 bash test/ratchet.sh <name> <pattern> <paths>`, with the
justfile's `*_pat`/`*_paths` variables. Every added pin is a file that main
changed since the merge base. For the four files both sides touched, I checked
that the matching lines are main's code.

| Ratchet | Before | After | Change |
|---|---:|---:|---|
| `db-open` | 101 | 105 | +4 main files (placement, fff_backend, materialize, perf_workloads_pty) |
| `api-bypass` | 267 | 278 | +11 main files |
| `daemon-import` | 38 | 37 | −1 (`hydrate_tracker.rs` no longer matches) |
| `frontend-db` | 186 | 197 | +11 main files |
| `frontend-git` | 145 | 149 | +4 main files |
| `cli-direct-connect` | 11 | 11 | — |

Other contract lists brought up to date:

- `test/dup-crates-ratchet.txt`: `signal-hook` shrank to one version.
- `test/mutating-verbs.tsv`: rows for main's AgentRun, LayoutWrite and
  ZoneAssign.
- `test/network-dependency-ratchet.txt`: the four portable crates.
- `test/dto-required-fields.txt`: main's shipped layout, session-search and
  zone fields.
- `docs/launch/claims.md` and `docs/launch/feature-clips.md`: `center.rs` is
  now at its `thegn-ui-core` path.

## Acceptance checks

All runs were local, at `nice -n 19`, outside `nix develop`. `nix develop`
fails here because `~/.cache/nix` is read-only, which is also why `thegn-host`
is built `--no-default-features` (the voice-native ALSA/whisper build needs the
dev shell).

| Check | Command | Result |
|---|---|---|
| Shared crates and svc compile | `cargo check --workspace --all-targets --exclude thegn-host --exclude thegn-voice` | **pass** |
| Host compiles | `cargo check -p thegn-host --no-default-features --all-targets` | **pass** |
| GUI compiles (Linux) | `cd gui && cargo check --all-targets` | **pass** |
| GUI compiles (macOS) | same command on the Mac builder | **not run**: Mac unreachable (below) |
| Shared and svc nextest | `cargo nextest run -p thegn-proto -p thegn-ui-core -p thegn-term -p thegn-client -p thegn-core -p thegn-svc --no-fail-fast` | **13323 / 13326 pass**, 16 skipped; the 3 failures are environment-only (below) |
| Host nextest | `cargo nextest run -p thegn-host` | **not run**: heavy builds go to the Mac, which is unreachable |
| Clippy | `cargo clippy -p thegn-{proto,ui-core,term,client,core,svc,host} --no-default-features --all-targets -- -D warnings` | **pass**, after two fixes (`rm_core` allow; a `nonminimal_bool` in main's `lead/mod.rs` that this clippy flags) |
| Grep ratchets | `just ratchets` | pass through `action_pin_test.py`, which needs PyYAML (dev shell only). The guards after it (`idle-poll`, `winsize`, `dup_crates`) pass when run by hand |
| Snapshots | `THEGN_UPDATE_SNAPSHOTS=1 cargo nextest run -p thegn-svc` | `control-v1.json` and the `control-api.md` route table regenerated; `plugin-api-0.6.json` unchanged |
| Format | `cargo fmt --all --check` | not clean. This shell's rustfmt 1.9.0 also flags files main never touched (e.g. `thegn-cas/src/lib.rs`), so it is not the dev shell's formatter. Only drift from the merge itself was fixed; run `nix fmt` on the Mac |
| Nothing to main | `git log origin/main..HEAD` | no push to `main` or GitHub |

### Failing tests

Shared crates and svc, final run. All three test files are byte-identical to
main; they fail because of this sandbox, not the merge:

- `thegn-core lead_sandbox::tests::seatbelt_profile_masks_then_reexposes_paths_and_limits_network`:
  `p("/var/run").canonicalize()` returns NotFound, because this sandbox has no
  `/var/run`.
- `thegn-core placement::tests::mosh_ssh_fallback_warns_and_refuses_without_dtach`:
  the fake launch runs with `PATH=<fake>:/usr/bin:/bin`. On NixOS those
  directories hold no tools, so the shell exits 1 instead of the expected 125.
- `thegn-core::sandbox_audit sealed_bwrap_real_backend_enforces_the_claimed_controls`:
  the sealed HOME sees host `~/.docker` and `~/.config` through this agent
  sandbox's own mounts.

Host nextest was not run, so host failures are unknown.

Merge-caused failures found and fixed along the way (11):

- 5 svc: idempotency fingerprint key order; clean-tree precondition;
  mutating-verbs rows; locality pin; dependency baseline.
- 6 shared: client resize JSON; plugin wire doc text; two proto API ratchets;
  LC-11 path; `Section` schema names.

## Deviations and open items

- **Mac blocked.** ssh to the Mac builder fails from this sandbox. With the user
  config: "Bad owner or permissions on ~/.ssh/config". With `-F /dev/null`: no
  host key is known for its alias. So the ref was not pushed to
  the Mac build checkout, and the macOS `gui` check and the host
  nextest were not run. Next step: run both on the Mac from this branch.
- **`thegn-media/src/lib.rs`** keeps the clean text merge (main's scoped
  `DEFAULT_MPD_SOCKET` plus parity's additive `pin_controls`), not strictly
  main's side, because the GUI calls `pin_controls`.
- **Main's host usage and weather poll extensions were dropped** in favour of
  parity's view topics: the proxy budget worker and its notifications,
  `merge_last_good`, and the weather placement poll. Main's tests for them were
  removed. The usage-network consent closure no longer starts a poll; the
  config reload rebuilds the topic. These features need re-homing in the
  daemon view producers.
- `panel.plain` is still read from `ui_state` at startup.
- The GUI workspace stays on its own `toml 0.8` / `sha2 0.10` pins (it is a
  separate workspace); only schemars moved, via proto.
- `layout_admin` now asks `AuthCtx::is_local_owner()` instead of comparing the
  literal `"local"` pairing ID. The result is the same, except that an
  admitted remote dispatch is now refused.
- Earlier uncommitted skill edits in this worktree were saved to
  `/tmp/gui-integ-preexisting-skill-edits.patch` before the merge.
- **Publishing.** The Lead pushes the branch to GitHub. It was not pushed
  anywhere from here.
