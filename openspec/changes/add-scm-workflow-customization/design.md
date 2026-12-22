# Design — SCM workflow customization

## 1. Audit of the current source-control setup (the THE-30 deliverable)

What exists today, verified against source:

| Area                              | Today                                                                                                                                                                                                                                                                                                                                                                                                                                            | File anchors                                                                                                                         |
| --------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------ |
| Read seam                         | `GitBackend` (thegn-svc, sync, no caps struct — the one seam without one): 8 required + 16 defaulted methods; `GixGit` native for exactly 4 local reads (`is_dirty`, `current_branch`, `branches`, `ahead_behind`), everything else `CliGit`                                                                                                                                                                                                     | `crates/thegn-svc/src/git/mod.rs:236,516,1215`                                                                                       |
| Writes                            | Always the git CLI, via `util::git_cmd`/`GitLoc` (env-scrubbed, `GIT_OPTIONAL_LOCKS=0`), serialized by the `thegn-git.lock` flock. Reads are bounded by `THEGN_GIT_READ_TIMEOUT_SECS`; general and network writes now have a deadline (1 hour for network verbs, 15 minutes for other writes; `THEGN_GIT_WRITE_TIMEOUT_SECS` overrides, `0` disables), while the two automated commit sites use a dedicated 120-second non-interactive deadline. | `crates/thegn-core/src/util.rs:314`, `crates/thegn-svc/src/git/background_commit.rs`, `crates/thegn-svc/src/git/plumbing.rs`         |
| Land flow                         | `attempt_land` → `fold::fold` → `merge-tree --write-tree` + `commit-tree -p tip -p branch` + `update-ref` CAS (≤5 retries); message hard-coded `Merge branch '<b>' (fold-actor)`; each branch folds against the running tip                                                                                                                                                                                                                      | `crates/thegn-host/src/integrate.rs:1036`, `crates/thegn-core/src/fold.rs:85,109`, `crates/thegn-svc/src/git/plumbing.rs:69,120,135` |
| Real `git merge` in the land path | only `regenerate_merge`: throwaway detached worktree, `merge --no-commit --no-ff`, lockfile regeneration, `write-tree` fed back to the fold                                                                                                                                                                                                                                                                                                      | `crates/thegn-host/src/integrate.rs:88`                                                                                              |
| Signing                           | `[git] override_gpg` applies to automated dirty snapshots; panel commits keep the per-commit `^S` inherit→sign→no-sign cycle (Y 328); fold commits honor `[merge_queue] sign_commits` through `commit-tree -S`. Both automated commit sites use the bounded non-interactive runner; key/format stay delegated to Git's active identity config.                                                                                                   | `crates/thegn-svc/src/git/background_commit.rs`, `crates/thegn-svc/src/git/plumbing.rs`, `crates/thegn-host/src/integrate.rs`        |
| Merge drivers / rerere            | zero hits; stageable diffs actively pin `--no-ext-diff --no-renames -c diff.noprefix=false` (`SANITIZED_DIFF`) so `git apply` round-trips                                                                                                                                                                                                                                                                                                        | `crates/thegn-svc/src/git/mod.rs:42`                                                                                                 |
| Config                            | `[git]`: `backend`, `override_gpg`, `merge_guard`, `auto_fetch{,_interval_secs,_min_interval_secs,_notify}`. Per-workspace overlays exist for `merge_queue`/`pr_queue` but **not** `[git]`; the doc comment on `MergeQueueOverlay` promises an untrusted `.thegn.*` `[merge_queue]` layer that `RepoConfigFile` does not actually carry                                                                                                          | `crates/thegn-core/src/config.rs:1598,1747,3574,820`                                                                                 |
| jj / hg / gitbutler               | zero code; roadmap group AS only                                                                                                                                                                                                                                                                                                                                                                                                                 | `tasks.md:1311`                                                                                                                      |
| doctor                            | probes engine selection + `git`/`gh` presence + merge-guard install; nothing about git version floors, signing, or drivers                                                                                                                                                                                                                                                                                                                       | `crates/thegn-host/src/cmd/doctor.rs:772,1081`                                                                                       |

The change is shaped by that audit: extend the existing chokepoints
(`fold.rs`, `plumbing.rs`, `integrate.rs`, `GitConfig`), never a parallel
mechanism.

## 2. Land strategy in the object DB

`config_enum! LandStrategy: "land strategy" { Merge = "merge", Squash =
"squash", Rebase = "rebase" | "linear" } default = Merge`, key
`[merge_queue] land_strategy`, overridable per workspace via the existing
`MergeQueueOverlay` (exhaustively destructured, so the compiler enforces the
overlay grows with the struct).

All three strategies keep the invariant that the target ref only advances by
object-DB fold + CAS, gated first:

- **merge** — today's path, unchanged.
- **squash** — same `merge_tree` result, but `commit_tree` with a **single**
  parent (the running tip); message template gains the folded subjects.
- **rebase** — replay the branch's commits one at a time:
  `merge-tree --write-tree --merge-base <parent> <tip> <commit>` per commit
  (a plumbing cherry-pick), each committed with a single parent. Any
  conflicting step defers the branch exactly like a conflicting merge fold —
  no partial replays land.

A branch already an ancestor of the tip stays a no-op under every strategy.
`merge_msg` becomes a template (`[merge_queue] land_message`) rendered with
the same brace-var engine `agent_task` prompts use (`{branch}`, `{target}`,
`{subjects}`) — one template engine, not two.

Rebase changes committer/author mapping: replayed commits keep the original
author, committer is the ambient git identity — same as `git rebase`. Noted
in the config docs, not softened.

## 3. Signing thegn's own commits

Two distinct fixes:

- **`snapshot_worktree` is a bug today**: it is a background commit that can
  hit a pinentry prompt. It gains `gpg_args(override_gpg)` like every other
  background history operation. No new config.
- **Fold/land signing is a policy**: `[merge_queue] sign_commits = false`.
  When on, `commit_tree` passes `-S` (which honors the user's
  `gpg.format`/`user.signingkey`, so GPG vs SSH signing needs no thegn
  switch). The guard rails:
  - Automated commits use a dedicated runner because the commit message must
    travel over stdin. It writes and explicitly closes that pipe before
    waiting, clears terminal/askpass/display prompt surfaces, and on Unix
    starts a new session so no controlling terminal can be inherited.
  - The commit-only deadline defaults to 120 seconds so remote/provider
    latency remains viable. `THEGN_BACKGROUND_COMMIT_TIMEOUT_SECS` is a narrow
    launcher/test seam, not a general Git-write or user-config timeout. On
    expiry the Unix process group is killed and the direct child is reaped.
    Output is captured to bounded temporary regular files rather than pipe
    readers, so even a non-Unix descendant retaining inherited output handles
    cannot hold the caller open. General `run_stdin` and network writes use the
    write deadline above.
  - A signing failure classifies like `GateClass::Error` — an infrastructure
    fault that stops the drain with a clear reason. It never marks the branch
    `needs_human` and never wakes the fixing agent, because the branch is not
    at fault (the same never-blame-a-good-branch rule the gate wrap follows).
  - `thegn doctor` reports signing readiness by performing a cheap
    non-interactive probe (sign a test blob under the active identity) only
    when `sign_commits` is on — the general Probe contract stays "no network,
    cheap", and this one is opt-in posture, not a seam probe.

Identity is out of scope: which `GNUPGHOME`/key signs is the active
environment's business (`add-decoupled-identities` binds it per profile/
bundle; the separately-scoped credential-broker work manages material). This
change never reads or stores key material.

## 4. Merge drivers and rerere in the fold

**Standing decision (THE-133, 17 October 2026): driver-governed work that
requires execution defers.** Isolated execution is separately owned by
THE-226. The fold checks conflicted paths against the repo's
`.gitattributes` declarations (`git check-attr merge -- <paths>`, batched and
off-loop) and refuses a conflicted path governed by a configured custom
driver. It does not invoke repository-configured drivers from the fold or its
throwaway worktree path. Clean folds and conflicts without a configured
custom driver continue through their existing paths. Whether
`merge-tree --write-tree` invokes a custom `merge=<driver>` via ll-merge on
every supported git version remains a fixture-audit follow-up; the refusal
policy applies regardless of that result.

`[merge_queue] rerere = false` (opt-in): conflict handling uses a queue-private
cache. Shared repository `rr-cache` entries are imported read-only; folds
never modify that cache. A rerere-resolved merge still runs the gate before
landing. Custom-driver conflicts remain deferred even when rerere is enabled.
**X 314 (weave merge driver) is explicitly not this.** That item is thegn
_authoring_ a semantic driver, which remains out of scope.

## 5. jj and Mercurial: the honest seam answer

**Question:** is jj support a provider seam or out of scope?

**Answer: a seam eventually (roadmap AS 587), coexistence now — and the spec
records why the seam is not this change.**

- The tempting framing — "swap `GitBackend` impls" — is wrong. `GitBackend`
  is a _read-engine_ seam (gix vs CLI over identical git semantics). thegn's
  substance is the write layer: `worktree add/remove`, the fold's
  `merge-tree`/`commit-tree`/`update-ref` CAS, the merge guard hook, branch
  checkout resync. Those are git-porcelain-shaped, and `GitLoc` itself is
  `git -C <path>`-shaped. A `VcsBackend` seam is real work at the layer AS
  587 describes, with `caps ⇔ optional ops` doing heavy lifting (jj has no
  index: `stage`/`unstage` are capability-absent, not emulated).
- The deeper mismatch is the **workspace model**: jj does not support
  `git worktree` at all — its analogue is `jj workspace`. thegn's core
  contract "each git worktree is a tab" therefore has no mechanical mapping;
  jj parity means teaching the worktree lifecycle a second backend
  (AS 589/590 territory), not just the diff/status reads.
- What users hit _today_ is the coexistence case: a colocated repo
  (`.jj/` beside `.git/`) where jj docs say external tools should "mostly use
  read-only git commands". thegn's read path (gix + CLI reads) is already
  safe there. The hazards are: detached HEAD is jj's _normal_ state (must not
  render as an error), jj **ignores the git index** (thegn's staging UI is
  misleading and its `git apply --cached` writes can be clobbered by jj's
  next auto-snapshot), background `git fetch` interleaving is called out by
  jj's own docs, and jj's conflict markers appear as `.jjconflict-*` trees.
  So this change ships **detection + degradation**: doctor line, sidebar
  badge, staging-surface notice, colocated repos excluded from `auto_fetch`
  unless `[git] auto_fetch_colocated = true`. Mutations are warned, not
  blocked — thegn is not jj's police, and blocking would strand users who
  know what they're doing.
- **Mercurial is ruled out**, on the record: ~3% and falling, no hosting
  momentum, zero mentions in this codebase or its roadmap, and none of the
  worktree/fold substance transfers. If AS ever lands the `VcsBackend` seam,
  hg is at most a `reserved` kind, never a commitment.

Detection is pure and cheap (a `.jj` directory check per workspace root,
cached with the glyph scan) — no `jj` subprocess is ever spawned in this
change.

## 6. Structural diff view (difftastic)

- **Read-only surfaces only.** The `SANITIZED_DIFF` contract is untouched and
  restated in the spec: anything that feeds `git apply`/staging pins
  `--no-ext-diff`. Structural rendering applies to the `Alt /` DiffView
  modal and `thegn wt diff --structural`; the panel's inline hunk previews keep
  the internal parser (they are hunk-addressable and feed staging entry
  points).
- **Invocation:** `difft --color always --width <content width>
--background <from theme mode> <old> <new>` via `GIT_EXTERNAL_DIFF`
  semantics on a `git diff` run _without_ the sanitizers (or direct file
  pairs from `cat-file` temp files — decided at implementation by whichever
  keeps rename handling sane). Every flag has a `DFT_*` env twin, which is
  the mechanism when routing through git. Guards: `--byte-limit`/
  `--graph-limit` set from config-defaulted caps, a wall-clock timeout, and
  any modal non-zero/oversize/parse-error outcome falls back to the internal
  unified view with a one-line notice. On the CLI, an unresolved tool falls
  back to internal output, while a resolved tool failure returns an error —
  difftastic's own README is candid that it scales poorly on large change sets.
- **Rendering:** difft emits SGR ANSI. A new **pure** `thegn-core` parser
  (ANSI SGR subset → styled cell runs) converts it for composition; truecolor
  is composed and quantized once at the existing `wire.rs` chokepoint, so no
  color literals appear at draw sites and the degradation invariant holds.
  The parser is substrate-free and lands under the 95% line gate with
  fixture-driven tests (recorded difft output).
- **Selection:** `[git] structural_diff = "off" | "auto" | "difft"`
  (default `off`; `auto` = structural when the tool resolves, internal
  otherwise), plus a modal-local `t` toggle. `difft` is registered as a
  resolvable tool with override-path and PATH lookup. Managed acquisition is
  deferred until THE-182 supplies a reviewed release pin; the current missing
  pin makes installation unavailable. The toggle has no global action id.
- **Known trap, decided here:** the default `[[tools]]` seed includes
  `diff = "git diff"`, which makes the native DiffView modal unreachable on a
  default install (`Action::Diff` prefers the tool). The structural view
  toggle lives _inside_ the modal, so this change keeps the seed as-is and
  routes `structural_diff != off` ahead of the `[[tools]] diff` lookup —
  setting the key is an explicit opt-in that should win over a seeded
  default. The CLI `--structural` flag forces structural mode even when the
  setting is `off`; the modal falls back to its internal view on tool failure,
  while a resolved tool failure from the CLI returns an error. Documented in
  the config example.

## 7. Event loop, rendering, schema, help (config.yaml checklist)

- **Wake path:** difft runs as a subprocess off-loop (`spawn_blocking` /
  `sched::spawn_bg`), result over a channel + one `TerminalWaker` pulse;
  `check-attr` and the signing probe likewise. jj detection piggybacks the
  existing glyph-scan cadence. Nothing polls; nothing new runs before the
  first frame.
- **Damage channels:** the DiffView modal and sidebar badge are chrome ⇒
  `Full` on change, exactly like today's modal open/close. No pane-output
  interaction; `render_plan` tests are untouched.
- **SQLite:** no schema change. (The jj flag rides the in-memory glyph model;
  if persistence proves wanted it joins the existing `glyph_cache` JSON
  without a `user_version` bump.)
- **Help:** the modal-local structural toggle and any changed DiffView key
  hints claim a `docs/help/` page (help + prose ratchets); the config
  reference page is generated, never hand-written. New badge glyph goes
  through `caps::active_glyphs()` (glyph-literal ratchet).

## 8. Security

- **Credential handling:** no new secrets, no key material. Signing delegates
  to the ambient gpg/ssh agent under the active identity
  (`add-decoupled-identities`); thegn passes `-S` and never sees a key. The
  doctor signing probe signs a throwaway blob and discards it. No raw tokens
  in config; no new `SecretRef` uses.
- **Subprocess surface:** `difft` executes with repo file content as input —
  untrusted input to a native parser. Managed acquisition is unavailable until
  THE-182 supplies a reviewed pin; currently users resolve an override path or
  PATH executable. The subprocess needs no network access and is bounded by
  timeout + byte/graph limits, runs under the same background-job ceilings
  (`wrap_background_argv` slice) as the gate when invoked from queue paths.
  Its output is parsed by thegn's own SGR-subset parser — unknown escape
  sequences are stripped, never forwarded to the terminal raw, so a
  malicious file cannot smuggle terminal control sequences through the diff
  view.
- **Custom merge drivers are user-configured arbitrary commands.** Under the
  17 October 2026 THE-133 decision, the fold identifies conflicted paths
  governed by configured custom drivers and refuses that candidate without
  executing the command. THE-226 owns any separately approved isolated
  execution. No thegn config key can define a driver command.
- **Blast radius of new writes:** signing changes commit objects only;
  strategy changes what the fold commits — both still behind the gate and the
  CAS advance, and both default to today's behaviour. rerere shares
  resolutions in a queue-private cache. Existing repository `rr-cache`
  entries may be imported read-only; the fold never writes the shared cache.
- **jj detection is read-only** (a directory existence check).
- All new keys resolve from the **trusted** config layers only; the untrusted
  `.thegn.*` repo overlay cannot set them (reconciled with
  `add-config-trust-resolution`).

## 9. Open questions

1. Does `merge-tree --write-tree` honor custom ll-merge drivers on the git
   versions thegn supports? Task 5.1's fixture audit remains unrun. Regardless
   of the answer, THE-133 requires refusal of driver-governed conflicts; this
   change does not route into arbitrary driver commands.
2. Should `land_strategy = "rebase"` update the _branch ref_ to the replayed
   commits after landing (so the worktree shows the landed linearized
   history), or leave the branch untouched like today's merge fold? Leaning
   untouched (least surprise; the worktree is removed on land anyway when
   lifecycle policy says so).
3. Signature _verification_ surfacing (`%G?` badges in the commits view) —
   deferred; read-side verification is a different feature with its own
   trust-model questions (whose keyring?).
4. Should `auto` structural diff also take over the panel's Full-width gitfull
   diff region? Deferred until the modal path proves the ANSI-cells renderer.
