# Managed Agents self-hosted worker spike

Date: 2026-12-12

## Question

Can a Claude Managed Agents `self_hosted` worker run inside a thegn Sprites
worktree so that Managed Agents drives the agent loop while the worker's tools
edit files visible to a thegn shell pane?

## Current code boundary

The thegn agent surface is a config-driven launcher for external CLI processes.
It does not host an agent loop or route model traffic. Sprites already provide
the remote worktree and interactive pane substrate. A Managed Agents worker
would be a separate process alongside the shell, not a change to the thegn
agent launcher for this proof.

## Prototype procedure

Use an existing disposable Sprites worktree with no sensitive checkout data.
Do not create a session until the worker-key isolation check below passes.

1. In Claude Console, create a `self_hosted` environment and generate its
   `ANTHROPIC_ENVIRONMENT_KEY`. Keep the key in the worker's secret injection
   path; do not put it in the worktree, image, shell startup files, or agent
   prompt.
2. Install Anthropic's `ant` CLI in the Sprite and start
   `ant beta:worker poll --workdir <absolute-thegn-worktree-path>` with the
   environment ID and key available only to the worker supervisor.
3. First prove that worker and tool execution are separated: the Managed
   Agents `bash` tool must not be able to read the key from its environment,
   process table, `/proc`, files, logs, or shared mounts. If the CLI worker
   cannot provide that boundary, stop and implement a per-session isolated
   tool runner that mounts only the worktree read/write and receives no
   environment key. Do not run an agent against the shared Sprite until this
   passes.
4. Open a second pane on the same Sprites worktree. From a control client,
   create a session targeting the self-hosted environment and ask it to write
   a unique marker file under the worktree. Confirm the file contents and
   checksum from the shell pane; make a small tracked-file edit and confirm
   the worktree's Git status sees it.
5. Stop the worker, verify the environment key is not in worktree files or
   captured output, and rotate the key if it may have escaped the worker
   boundary.

This is a reproducible experiment design, not a run report. The current lane
has no Anthropic Console environment/key or connected Sprites account to run
it, so no live worker or shared-file observation is claimed.

## Environment-key custody and responsibility

Anthropic says the environment key is generated in Claude Console and
authorizes polling one environment's queue and submitting results. Anthropic
recommends a secrets manager rather than image or environment files and places
key storage, rotation, egress policy, worker hardening, and untrusted workload
isolation on the self-host operator. Its security guidance also recommends
separating workspaces and environments at trust boundaries. Because tools run
on the worker, the proof must establish that tool execution cannot read the
worker credential before treating a shared Sprite as safe.

## Capability tradeoffs

Self-hosted environments do not accept `file` or `github_repository` session
resources, do not discover repository skills, do not provide vault-backed
environment-variable credentials, and do not include the cloud sandbox's
preinstalled runtimes and packages. Input files and repository checkout must
be staged by the operator. A self-hosted worker supports `memory_store` only
through the worker/SDK path; this prototype should avoid depending on it.

## Cost model

The published Claude Platform Managed Agents baseline is standard model-token
charges plus $0.08 USD per running session-hour, but Anthropic's pricing page
specifically says to contact the account team for self-hosted Managed Agents
pricing. Do not assume that baseline applies to this environment; confirm the
account quote before budgeting. Sprites currently lists $0.0385 per CPU-hour,
$0.021875 per GB-hour of actual memory, plus hot or cold storage at $0.000683
or $0.000027 per GB-hour. The costs are additive: any applicable Managed
Agents session/runtime and model charges, Sprites active CPU/RAM/storage, and
local worktree, egress, or secret-management overhead. At the sample average
workload of 0.6 CPU and 1.5 GB RAM, one active Sprite hour is roughly $0.055
for CPU and memory, plus storage. Actual Sprite usage is workload dependent.

## Decision

**Provisional no-go for a productized thegn mode; go only for the contained
one-session proof above.** The shared filesystem is straightforward if the
worker and pane point at the same checkout, but that does not establish a safe
key boundary. The only clear product advantage is thegn's already-supported
interactive Sprites worktree and its local toolchain; self-hosted execution
does not make the agent/model loop self-hosted or remove Managed Agents
metering. Reconsider a mode only after a live proof demonstrates shared-file
visibility and key isolation, and confirms Anthropic access and account-level
pricing.

This recommendation is recorded locally for review. It has not been added to
the Linear epic because no Linear connection is available in this lane.

## Sources

- [Anthropic: self-hosted sandboxes quickstart](https://platform.claude.com/docs/en/managed-agents/self-hosted-sandboxes)
- [Anthropic: choosing an environment](https://platform.claude.com/docs/en/managed-agents/choosing-an-environment)
- [Anthropic: self-hosted sandbox security model](https://platform.claude.com/docs/en/managed-agents/self-hosted-sandboxes-security)
- [Anthropic: pricing](https://platform.claude.com/docs/en/about-claude/pricing)
- [Fly.io: Sprites pricing](https://fly.io/sprites/)
