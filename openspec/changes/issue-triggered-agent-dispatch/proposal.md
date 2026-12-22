# Dispatch configured agents from tracker issues

Linear: THE-2720. Research input: THE-2716 (2026-11-25).

## Why

thegn already has issue providers, issue-to-worktree creation, tracked agent
dispatch, the Lead dispatcher, remote build placements, and a PR merge queue.
The missing product decision is how an issue event is trusted, mapped to a
repository and configured agent, and driven through those existing surfaces
with durable status, approval, failure, and cost reporting.

The existing `add-issue-autopilot` proposal covers a narrower opt-in pickup
loop. It deliberately excludes webhooks and multi-host claims. This change
defines the provider-neutral dispatch contract and delivery slices that can
reuse its worktree and PR handoff without making a second scheduler.

## What Changes

- Define one normalized, durable issue-trigger envelope for Linear, GitHub
  Issues, Jira, and user selection in the Issues view.
- Use tracker polling for a local interactive instance. Permit authenticated
  webhooks only at an explicitly configured reachable headless daemon, feeding
  the same durable inbox and idempotent dispatcher.
- Resolve an issue to exactly one configured repository and an allowlisted
  agent policy using trusted account, team/project, label, and team mappings.
  Ambiguous or missing mappings stop for a human; issue text cannot select
  commands, credentials, repositories, or execution placements.
- Make the Lead the policy-driven dispatcher through its scoped tools. It may
  request approved worktree, agent, and build actions; thegn owns admission,
  persistence, lifecycle transitions, and final side effects.
- Define status synchronization in both directions, human approval gates,
  retry and recovery behavior, and reporting of progress, PR links, and
  measured costs.
- Route optional builds and tests through the repository's configured Sprites
  or Vercel placement, preserving the existing sandbox and job policy.

## Decisions

- Provider callbacks and polling produce the same versioned event envelope;
  provider-specific payloads do not enter dispatch policy.
- Every trigger must pass source authentication, actor authorization,
  repository mapping, agent allowlisting, and durable idempotency admission
  before a worktree or agent is created.
- Manual issue selection uses the same admission and journal as automatic
  triggers, with an explicit user confirmation for resolved repository and
  agent before launch.
- Status writes are narrowly mapped and loop-suppressed. A human edit always
  wins over a stale automation update and can pause or cancel a run according
  to configured policy.
- The Lead is a dispatcher, not a privileged shell or a scheduler. The durable
  run journal is authoritative across Lead restarts, and no stage is advanced
  from the Lead's unrecorded memory.
- PR approval and merge remain with the existing PR queue, configured approval
  policy, and forge branch protection. Dispatch cannot approve or merge.

## Out of Scope

- Implementing or changing tracker, agent, sandbox, build, or forge provider
  APIs in this design lane.
- Replacing the existing issue-autopilot proposal or PR queue. Implementation
  slices must reconcile with them before adding behavior to overlapping
  requirements.
- Arbitrary user-authored automation graphs, issue-body commands, or automatic
  repository discovery from untrusted issue text.
- Cross-tenant dispatch or shared hosted service tenancy.

## Impact

- Roadmap: Agent & Workflow Platform; this design is the THE-2720 parent for
  separately owned intake, mapping/policy, lifecycle, and reporting slices.
- Specs: new `issue-dispatch` contract; related work composes with
  `issue-tracking`, `agent-orchestration`, `control-plane`, and `pr-queue`.
- Existing proposals: coordinate with `add-issue-autopilot` (THE-127),
  `add-agent-task-engine`, `add-lead-tab`, remote execution and `add-pr-queue`.
- No user-visible behavior changes in this design lane. Later interactive
  actions must follow the action, capability, tracker-provider, and help-page
  extension recipes.
