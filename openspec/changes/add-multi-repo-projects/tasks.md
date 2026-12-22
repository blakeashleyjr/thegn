# Tasks

> **Implementation status.** The initial substrate — persisted program
> membership, batched feature creation, canonical `thegn program` CLI, catalog
> scopes, and help — has landed. The pure feature-set derivation helper exists,
> but program hydration and outcome reporting remain incomplete (§2.1).
> Sidebar program headers (§4), program-scoped
> aggregation (§5), and batched merge enqueue (§3.3) remain incomplete. Database
> and store identifiers retain `project` for compatibility; user-facing
> terminology is `program`.

## 1. Data model (thegn-core)

- [x] 1.1 `projects` table (unique name, `position`) + nullable
      `workspaces.project_id` — additive migration (`user_version` 54) —
      **migration tests** (pre-migration rows survive; idempotent re-open).
- [x] 1.2 `ProjectStore` (`db_projects.rs`): `create`/`rename`/`list` (member
      counts)/`delete(force)` (refuses non-empty unless forced; force
      unassigns members)/`assign`/`project_of_workspace`/`project_members`/
      `set_project_order` — **unit tests** (zones' `db_zones.rs` template).

## 2. Feature-set model (thegn-core, pure)

- [ ] 2.1 `project::feature_sets(members, worktrees)` — group worktrees by
      exact branch-name equality across member repos; deterministic order;
      sparse sets — **table tests covering exact-name variants, shuffled
      inputs, missing/unavailable listings, and checkout paths; 95% pure-core
      line-coverage gate**. (The derivation helper exists; hydration wiring
      and the full coverage gate remain open.)
- [x] 2.2 Batched-create plan (`project::plan_batched_create`): resolve ONE
      branch name (prefix + literal feature name, no per-repo prefix
      re-application), classify
      members create/exists-attach/subset(`--repos`) — pure planner — **unit
      tests**.

## 3. CLI + capability catalog (thegn-host)

- [x] 3.1 `thegn program list|create|rename|rm [--force]|assign` mirroring
      `thegn zone` grammar; `--json` via the one emitter.
- [x] 3.2 `thegn wt new --program [--repos]` executes the plan per member via
      the existing `thegn_core::worktree` pipeline; per-member outcome
      report; re-run attaches (`exists`) — no rollback of siblings; non-zero
      exit on any member failure.
- [ ] 3.3 `thegn merge add --program <p> --feature <branch>`: enqueue the
      feature set's branches as independent per-repo queue rows; per-member
      report. No drain changes.
- [x] 3.4 CATALOG rows (`program.list|create|rename|rm|assign|new_feature`)
      gated by `required_scope` (list read-scoped, rest write-scoped);
      OPERATOR surface (CLI implemented, HTTP/gRPC excused in SURFACE_GAPS;
      MCP/plugin await the in-flight write-tool scope-gating branch).
- [x] 3.5 `test/smoke.sh`: batched create across the `alpha`+`beta` fixture
      repos (gpgsign off via isolated HOME, isolated `XDG_STATE_HOME`),
      re-run attaches, `--repos` subset, delete-refused/emptied paths.

## 4. Sidebar (thegn-host) — DEFERRED (phase 2)

Depends on `stabilize-sidebar-internals` + `add-sidebar-folder-ordering`
(both code-complete on main). Large render/hydration change — deferred to a
pass with the full test + e2e suite (see status note above).

- [ ] 4.1 Program header rows grouping member workspaces (name, member
      count, tier-granular attention rollup); other workspaces after the groups.
- [ ] 4.2 Collapse (tombstone-free `ui_state`, prefix-pruned on program
      delete) + program reorder (keyboard + drag, `set_project_order`) —
      **row-partition unit tests**. (`set_project_order` already shipped.)
- [ ] 4.3 Glyphs via `caps::active_glyphs()` only; damage channel `Full`.
- [ ] 4.4 e2e: re-record affected muse baselines if a frame changes.

## 5. Program-scoped aggregation — DEFERRED (phase 2)

- [ ] 5.1 `cross-worktree-aggregation` model accepts a program scope; labels
      repo-qualified; deterministic order — **pure unit tests**.
- [ ] 5.2 Populate off the loop; channel + `TerminalWaker`; no new polling.

## 6. Help + docs

- [x] 6.1 `docs/help/projects.md` (registered in `pages.rs`) documents the
      `thegn program` CLI + `wt new --program`, disambiguates tracker
      `project_key`/`project_id`, and states that sidebar grouping and
      program-scoped aggregation remain incomplete. Update this page when
      those workflows ship. Merge enqueue remains unimplemented and must be
      documented with its per-repository outcomes when delivered.
- [x] 6.2 CLI reference/completions regenerate from clap automatically (the
      new `program` command + `wt new` flags appear with no hand-edit); no new
      config key ships.

## 7. Validation

- [ ] 7.1 `openspec validate add-multi-repo-projects --strict` clean after
      reconciliation (not run in this lane).
- [ ] 7.2 Run `just ci` once, when the implementation is complete (pre-PR
      gate — not per-edit). Deferred to the land gate.
