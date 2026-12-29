# Delivery state governance

The repository stores delivery metadata in [`delivery/projects.json`](../delivery/projects.json),
change rows in [`delivery/entries/`](../delivery/entries/), and issue rows in
[`delivery/issues/`](../delivery/issues/). Each change and issue has one JSON file whose name
matches its row key. To add a row, create its file instead of editing a shared array. The assembled
views use [`delivery/schema.json`](../delivery/schema.json) and
[`delivery/issues-schema.json`](../delivery/issues-schema.json).
`python3 scripts/delivery_state.py validate` checks both views, their exact
back-references, and repository state. Linear remains the workflow tracker, but
an unavailable tracker must never make a source-tree gate unavailable.

## Choosing Linear or OpenSpec

Use Linear for requests, assignment, sequencing, acceptance criteria and closure. A tracking epic can point to child issues that own the behavior. For documentation, investigation, or a fix that restores an existing requirement, link the evidence and existing contract. Regression reports should cite the governing [checkout-scope requirement](../openspec/specs/forge/spec.md#requirement-current-branch-pr-lookup-has-explicit-checkout-scope) and [exact diff-anchor requirement](../openspec/specs/panel/spec.md#requirement-full-in-app-pr-workflow-view) when applicable. A reviewed active inventory entry can carry a `no_spec_rationale` when it has no owning change. Check for an existing change before opening one.

Use OpenSpec when the accepted behavior itself changes, including developer-workflow behavior such as which SDK a platform-specific development shell provides. Keep its requirements, platform scenarios and delta with the implementation so a reviewer can compare two commits offline and the strict validator can catch drift. Put a link to the change in Linear. Keep priority, assignee, backlog commentary and sprint status there. The checked-in lifecycle describes delivery of the change, which can differ from the state of a multi-change issue.

Provider implementations that consume a shared worker contract keep their
HTTP and reconnect behavior in the owning change tasks and link the provider
issue in both delivery ledgers; THE-2851 is the Managed Agents client contract.

**Evaluation on 2026-11-18.** The offline validator passed for 66 reviewed active issues. Ten had explicit reasons for having no spec. THE-41 is a tracking epic whose children own the contracts. THE-21 links to the typed-event automation change and its checked and outstanding tasks. These are examples of two different units of work. A Linear-only workflow would need a replacement for versioned behavior, offline validation, and branch-by-branch review. Making OpenSpec own the backlog would duplicate the team's existing triage and lose the issue relationships people use. Keep the split and use `just agent-context <issue>` to navigate it. This evaluation used the checked-in inventory and the prior private linear-reconciliation record (2026-09-08).

At wave close, the integrator checks for duplicated acceptance text or spec changes that only track status, records examples in the owning issue, and runs the read-only reconciliation below against a fresh export when available. Revisit the split if a representative wave can preserve all three properties with fewer handoffs.

## What the ledger means

Every directory directly under `openspec/changes/` has exactly one entry. An
entry records:

- lifecycle: `proposed`, `active`, `delivered-awaiting-archive`, or `archived`;
- the delivery date for `delivered-awaiting-archive`, which starts a seven-day
  reconciliation window;
- disposition: alpha delivery, deferred strategic work, a residual split,
  superseded/retirement work, or a verification-gated implementation;
- one or more Linear issue/project owners, or a reviewed rationale for having
  no tracker owner; and
- a short statement of the remaining or retirement outcome.

Separately, every reviewed active delivery issue appears in the issue
inventory with its project and sorted OpenSpec changes, or an explicit reviewed
reason why it is a tracking-only/no-spec item. This second source is deliberate:
deriving the issue list from change owners would make a newly accepted issue
with no change invisible. The gate compares both directions, so missing issue
rows, missing change rows, asymmetric links, and project disagreement fail
offline.

The validator derives the active directory set and task progress. It fails for
unmapped directories or issues, stale active entries, unknown projects, invalid
issue identifiers, completed task ledgers still called active, unchecked work
called delivered, delivery awaiting archive for more than seven days, missing
successor paths, and active references to archived changes. Neither source has a
stored total: `python3
scripts/delivery_state.py report` derives current lifecycle, disposition,
issue, project-link, and task totals.

## Normal gates

`just lint` includes `delivery-check`, the offline schema/lifecycle/ownership
gate and its negative fixtures. `just test` runs one workspace-wide nextest
suite, then performs a warm contract-discovery assertion that the generated
plugin API/support contract, generated control-v1 schema, and capability-owned
surface-gap ledger are all represented by at least the pinned seven tests. If
the workspace suite fails, `contract-ratchets` runs as the owner-labelled
diagnostic; it remains available as a focused developer command. The fast
validator also checks that public plugin version, extension-point, and
control-scope documentation matches the generated plugin snapshot.

Failures name the owning capability or active change. Update a generated
snapshot only after making an explicit compatibility decision; do not weaken a
ratchet merely to make a gate green.

## Read-only tracker reconciliation

The default validator and report do not import an HTTP client, inspect tracker
credentials, or contact Linear. To compare repository ownership with a
separately exported read-only issue list, run:

```sh
python3 scripts/delivery_state.py report \
  --linear-json /path/to/read-only-linear-issues.json
```

The export may be either an issue array or `{ "issues": [...] }`. Each issue
needs `identifier` (or an `id` containing `THE-…`), `project`, and `status`.
Project mismatches, missing issues,
terminal issues still called active, and active issues in a delivery project
that are absent from the checked-in issue inventory are reported as drift. This
command never closes, edits, or reprioritizes an issue. Output is bounded to the
first 100 drift details while preserving the full count and a truncation marker
in JSON.

## Maintainer closure checklist

Before closing an issue or archiving its OpenSpec change:

1. Re-read the issue acceptance criteria, proposal, design, delta specs, and
   task ledger; separate residual work instead of erasing it.
2. Cite the implementation, tests, and any required real-platform/live-service
   evidence. Check only tasks supported by that evidence.
3. Run strict validation for the affected OpenSpec change and the focused tests
   named by its acceptance criteria.
4. Run `just delivery-check` and the relevant generated-contract/surface
   ratchets. Run the normal repository gate required by the change.
5. Set the ledger lifecycle to `delivered-awaiting-archive` and record
   `delivered_at` only when no required task remains. Archive within seven days.
   Verification-gated work stays active until its named environment has actually
   been exercised.
6. Archive through the normal OpenSpec workflow, then update or remove the
   change entry and active-issue entry in the same reviewed change. Preserve
   every still-shared issue/change link. Never leave an archived directory
   referenced as in-flight work or a closed issue in the active inventory.
7. Re-run `just delivery-check` after the archive.
8. Only then apply the separately authorized Linear transition and add a concise
   reconciliation comment with code/spec/test evidence and links to any residual
   issues. CI and this script never mutate Linear.

For a shared active change, closing one delivered issue removes only that issue's
owner and issue-inventory row. The change remains active with every remaining
owner and back-reference intact; it is archived only when its full accepted scope
is delivered. This is the required transition for THE-131 while the remaining SCM
customization issues stay open.

Superseded proposals are not implemented merely to empty the directory. Point
them at their canonical successor, reconcile any accepted historical behavior,
and archive them through the same checklist.
