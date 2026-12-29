# Competitive learnings and positioning draft

Internal copy and product-priority notes from the competitive scan dated
2026-11-25. This is not published copy or a product commitment. Recheck each
competitor page before publishing comparisons; product surfaces and pricing
change quickly.

## Positioning

### Draft line

> A local-first terminal workspace for coding agents: work in parallel Git
> worktrees, review diffs and PR/CI state, and queue finished branches locally.
> Bring the command-line agents and accounts you already use; choose a remote
> environment when a task needs one.

This wording is grounded in current product behavior. The terminal workspace
and panes are local; configured worktree placement can use remote providers.
The right panel shows PR/CI state when configured, and the local merge queue
is built in. Sandboxed panes are available locally, with documented backend
limits; Sprites and other providers are optional remote environments. See the
[README](../../README.md), [comparison help](../help/comparison.md),
[sandboxing help](../help/sandboxing.md), [Sprites help](../help/sprites.md),
and [merge queue help](../help/merge-queue.md).

### Requested message, pending owner approval

> Use any agent on your own subscription with no markup. Run parallel worktrees
> with real sandboxes locally or in microVMs. Keep work local unless you
> choose a cloud environment. No credits or request caps.

Do not publish this wording yet. The repository says agents are external CLIs
and that thegn has no announced business model; it does not establish a
commercial promise of no markup, credits, or request caps. A user's agent
subscription is governed by that provider's terms and limits. “Real sandboxes”
and “microVMs” also overstate the uniformity of local backends and remote
providers. Confirm business policy and name the exact backends before adopting
these claims. The current copy ledger also cautions against broad sandbox
claims: [launch claims](claims.md), [sandbox security model](../help/sandbox-security-model.md).

## Comparison page drafts

These are launch-copy directions for later pages, not an assertion that every
listed product lacks thegn's features. Use a specific workflow and current
source evidence on each page. Avoid feature checklists that flatten different
product categories.

| Page                                      | Draft angle                                                                                                                                                                                                                                    | Evidence and copy guard                                                                                                                                                                                                                                                                                                                                             |
| ----------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **thegn vs Warp / Oz**                    | Oz centers on orchestrating agents across local and cloud environments. thegn centers on a local terminal workspace where Git worktrees are the tabs and the review/merge workflow stays beside the panes.                                     | Oz is not cloud-only. Say where thegn's workspace is centered; do not imply Oz cannot run locally. [Oz](https://www.warp.dev/oz), [thegn comparison](../help/comparison.md).                                                                                                                                                                                        |
| **thegn vs Boxes.dev, Blocks, and Kadmo** | These products connect agents to cloud environments, events, reviews, or playbooks. thegn is for people who want to organize work in a terminal-native, worktree-centered workspace and choose remote placement task by task.                  | Capabilities differ across the three products. Boxes.dev emphasizes cloud devboxes, Blocks connects agents to team tools and automations, and Kadmo offers agent jobs and gated playbooks. Do not group them as identical cloud IDEs. [Boxes.dev](https://boxes.dev/), [Blocks](https://docs.blocks.team/using-blocks/welcome), [Kadmo](https://docs.kadmo.ai/).    |
| **thegn vs Merlin and Type.com**          | Merlin routes team requests to agents running on connected machines; Type.com combines shared spaces, automations, and managed agents. thegn gives the local machine a persistent terminal/worktree workspace and local review queue.          | Neither is accurately described only as a Slack bot. Merlin supports Slack, Linear, GitHub and local runtimes; Type.com supports several triggers and connected subscriptions. Do not claim that they always require cloud execution or resell every provider request. [Merlin](https://usemerlin.ai/docs/how-merlin-works), [Type.com](https://type.com/evaluate). |
| **thegn vs tmux and Zellij**              | Keep the multiplexer comparison concrete: thegn makes repositories and Git worktrees first-class workspace navigation, with diff, PR/CI and merge-queue surfaces alongside terminal panes.                                                     | tmux and Zellij remain strong general-purpose multiplexers. thegn has its own keymap and is not config- or plugin-compatible with them. Match the existing balanced wording in [comparison help](../help/comparison.md).                                                                                                                                            |
| **thegn vs Cursor**                       | Cursor is an editor-centered coding environment; thegn is a terminal-centered workspace for repositories, worktrees, panes, and review/merge flow. Choose based on whether the editor or the terminal workspace is the center of the workflow. | Cursor has agent and worktree features, so avoid claiming that it lacks parallel work. State the specific workflow being compared and recheck its current documentation before publication.                                                                                                                                                                         |

### Draft page copy

#### thegn vs Warp / Oz

Warp Oz is built to orchestrate coding agents across local and cloud
environments. thegn starts with a different work surface: a terminal workspace
where repositories and Git worktrees organize your panes, diffs, and branch
review. Keep work on your machine, or choose a remote environment when the
task calls for it.

Choose thegn when the terminal and the worktree are where you want to manage
coding work. Choose Oz when you want its agent orchestration and automation
surfaces. Both can span local and remote work; compare the workflow you need.

#### thegn vs Boxes.dev, Blocks, and Kadmo

Boxes.dev, Blocks, and Kadmo each add ways to run or coordinate coding agents
with cloud environments, team tools, or repeatable workflows. thegn is a
terminal-native workspace organized around local Git worktrees, panes, and
review. You can keep a task local or select a configured remote environment.

Choose thegn when you want worktree navigation and terminal sessions at the
center of your workflow. Choose a cloud agent platform when its managed
machines, triggers, team integrations, or playbooks fit the way your team
assigns work. These products differ; compare the setup and control surfaces
you need rather than treating them as one category.

#### thegn vs Merlin and Type.com

Merlin brings requests from team conversations and trackers to coding agents
running on connected machines. Type.com provides shared spaces, automations,
and managed agents, with options to connect eligible subscriptions. thegn is a
local terminal workspace for Git worktrees and panes, with diffs and a local
merge queue alongside the work.

Choose thegn when you want to stay in a terminal and manage branches as
worktrees. Choose Merlin or Type.com when requests should start from team
conversations, automations, or shared spaces. Their execution and account
options vary, so check the current provider and deployment details.

#### thegn vs tmux and Zellij

tmux and Zellij are general-purpose terminal multiplexers with their own
strengths and established workflows. thegn makes Git repositories and
worktrees first-class workspace navigation: each worktree gets its own tabs
and panes, with diff, PR/CI, and merge-queue surfaces in the same application.

Choose tmux or Zellij when you want their configuration, plugins, or familiar
server workflows. Choose thegn when you want your terminal workspace organized
around Git worktrees. thegn has its own keymap and does not load tmux or Zellij
configuration or plugins.

#### thegn vs Cursor

Cursor brings an editor and coding-agent workflow together. thegn is a
terminal-native workspace: repositories, Git worktrees, and panes organize the
work, with diff, PR/CI, and merge-queue views nearby.

Choose Cursor when you want the editor to be your main work surface. Choose
thegn when you want the terminal workspace and worktree lifecycle to be the
main surface. Both offer agent-oriented workflows; compare the exact editor,
terminal, and worktree features your day-to-day work depends on.

## Scan pattern

The useful shared pattern is that agent products are adding orchestration,
shared context, triggers, remote execution, and run visibility around coding
agents. They do not form one uniform “cloud/chat/IDE layer”: several connect to
agents running on a user's machine, and several can use a user's existing
subscription. thegn's clearer distinction is its local terminal workspace,
first-class Git worktrees, and integrated local review/merge flow, with remote
execution as an option. This is a positioning distinction, not a claim that
competitors lack those individual capabilities.

## Product ideas after launch

Priorities and effort estimates below preserve the scan's ranking. These are
ideas for later evaluation, not launch commitments.

| Rank | Idea                                                                                                                                                                                | Effort | Notes                                                                                                                                 |
| ---: | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------ | ------------------------------------------------------------------------------------------------------------------------------------- |
|    1 | Show token and compute cost per worktree/run, warn at 80% of a user-set budget, and optionally pause or cap.                                                                        | S–M    | The scan says this builds on THE-2707/THE-2715. Confirm what those issues delivered and which costs can be attributed before scoping. |
|    2 | Start work from Linear/GitHub assignments, labels, mentions, CI failures, or schedules; create a worktree, run an agent, send the result and cost back, and land through the queue. | M–L    | Integrations, idempotency, permissions, and queue admission need separate product/security design.                                    |
|    3 | Make an agent verdict a required CI check or merge-queue gate.                                                                                                                      | M      | Define the verdict contract and failure/override behavior.                                                                            |
|    4 | Hand a worktree to Sprites in detached mode, notify when done, and expose a read-only web/mobile status link.                                                                       | M–L    | Depends on a durable remote run lifecycle and an access-controlled status surface.                                                    |
|    5 | Bundle transcript, steps, diff, PR, and cost for sharing; add a step timeline in the right panel.                                                                                   | M      | Treat transcripts and links as sensitive work artifacts.                                                                              |
|    6 | Stop, steer, or fork a running agent from the palette or a notification, including forking into a new worktree.                                                                     | M      | Define safe cancellation and fork semantics for active tool calls.                                                                    |
|    7 | Let an agent draft a Sprite golden-snapshot setup recipe from a repository.                                                                                                         | M      | Require review before executing or saving generated setup.                                                                            |
|    8 | Add gated multi-step playbooks with pass/stop/pause and retry of only the failed step.                                                                                              | M–H    | Reuse pipeline concepts only after verifying current pipeline behavior meets the product needs.                                       |
|    9 | Pick model/effort per step and save named agent presets.                                                                                                                            | S      | Keep provider-specific options explicit.                                                                                              |
|   10 | Capture tested skills as exported `SKILL.md` files and provide a team skills registry.                                                                                              | H      | Test capture quality, provenance, and team distribution before proposing implementation.                                              |

Avoid copying an unsigned macOS-only first-run experience, AI-first defaults,
changing credit schemes, or pricing that splits bills opaquely across model and
compute usage.

## Sources reviewed

The original scan named CleanSlate, Type.com, Merlin, Warp Oz, Boxes.dev,
Kadmo, and Blocks. Current public references reviewed for this draft:

- [CleanSlate](https://thewariend.com/cleanslate) and its
  [GitHub repository](https://github.com/TheWariend/CleanSlate).
- [Type.com technical overview](https://type.com/evaluate).
- [Merlin: how it works](https://usemerlin.ai/docs/how-merlin-works).
- [Warp Oz](https://www.warp.dev/oz).
- [Boxes.dev](https://boxes.dev/).
- [Kadmo documentation](https://docs.kadmo.ai/).
- [Blocks documentation](https://docs.blocks.team/using-blocks/welcome).

The competitor descriptions above are deliberately narrow summaries of those
pages as reviewed on 2026-12-18. They are not exhaustive capability or pricing
reviews.
