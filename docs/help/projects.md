---
id: projects
title: Programs (multi-repo groups)
order: 3
---

# Programs

A **program** groups several projects (repos) that you work on together — one
feature that spans an `api`, a `web`, and a `shared-lib`. It is a grouping
layer _above_ projects: a project is exactly one repo, and each git worktree
is still a tab. A program records “these repos belong together” and lets you
create a feature across all of them in one command.

Programs are **grouping only — they carry no policy.** Assigning a program
never changes a project's credentials, egress, budget, sandbox, or env
bundles. That sub-scoping is what **zones** do (`thegn zone`), and the two are
independent: a project may be in one zone _and_ one program at once, and a
program may even span zones.

The panel header shows the worktree's zone as `zone <name>` (nothing when the
worktree is unzoned; a failed read shows `zone ?`). Sidebar workspace headers
show the same chip (`!` marks a zone without a `[zone.<name>]` policy). Assign
a workspace with the palette action **Assign workspace to zone…** or
`thegn zone assign`; unassigning or moving zones confirms with cancel as the
default. See [[panel]] and [[sidebar]].

Programs group repos for cross-repo work; [[workspaces-and-worktrees]] covers
the individual projects and worktree lifecycle.

> **Not the tracker “project”.** `[issues] project_key` / `project_id` in your
> config name a project in your issue tracker (GitHub/GitLab/Linear/…). That is
> unrelated to `thegn program`, which groups repos in a multi-repo program.
> The old `thegn project` spelling remains a deprecated compatibility alias
> for this program command during the three-release compatibility window.

## Managing programs

Membership is recorded explicitly — never guessed from a filesystem path.

| Command                              | What it does                                                                                   |
| ------------------------------------ | ---------------------------------------------------------------------------------------------- |
| `thegn program list [--json]`        | List programs and their member counts                                                          |
| `thegn program create <name>`        | Create a program                                                                               |
| `thegn program rename <name> <new>`  | Rename a program                                                                               |
| `thegn program rm <name> [--force]`  | Delete a program (refused while non-empty unless `--force`, which unassigns its members first) |
| `thegn program assign <name> [repo]` | Assign a repo to a program (repo defaults to the current directory's repo root)                |
| `thegn program assign none [repo]`   | Unassign a repo from its program                                                               |

`assign` refuses an explicitly empty path or a path that is not inside a git
repository and assigns nothing. Omitting `[repo]` uses the current directory's
repo root. `assign none` still accepts the path a repo was stored under, so a
repo deleted since it was assigned can be unassigned.

The equivalent `thegn project …` forms still execute the same multi-repo
operation and print a deprecation warning naming `thegn program …`.

## Creating a feature across repos

`thegn wt new <name> --program <p>` resolves **one** linked branch name (your
configured `branch_prefix` + `<name>` exactly, applied once) and creates that
exact branch plus a worktree in every member repo. `<name>` is never
normalized: `payments/retry`, `payments-retry` and `payments_retry` are three
different features, and a name that is not a valid Git branch name (e.g. one
with spaces) is refused with a suggested literal instead of being slugged:

```sh
thegn program create shop
thegn program assign shop /code/api
thegn program assign shop /code/web
thegn program assign shop /code/shared-lib

thegn wt new payments-retry --program shop
# creates branch tg/payments-retry + a worktree in api, web, and shared-lib
```

- **`--repos api,web`** restricts creation to a named subset of members.
  An empty list (`--repos ""`) is refused: name at least one member.
- Each member runs the ordinary per-repo create pipeline independently. The
  command prints a **per-member outcome** (`created` / `exists` / `failed`),
  and its exit code is non-zero if any member failed.
- **Nothing is rolled back** when one member fails. Re-run the same command:
  members that already have the branch are reported `exists` and skipped, and
  the failed member is attempted again. Add `--json` for one machine-readable
  object covering every member.

- If Git cannot read a member's branch (for example, the repository is
  unreadable or the Git call times out), that member is `failed` with the
  reason instead of being treated as branch-absent and created. With
  `--repos`, only selected members count.

The cross-repo link is **branch-name equality** — there is no super-repo, no
manifest, no stored link. A same-named branch you create by hand (`git
worktree add`) in a member repo simply belongs to the same feature.

## Not yet

Program header navigation, program-scoped Across aggregation, and
`thegn merge add --program <p> --feature <branch>` are not available yet.
Merge queues remain independent per repository. A future batched enqueue
will not provide atomic cross-repository landing; ordered cross-repository
draining (`land_order`, walked stop-on-failure) remains a separate follow-up.
