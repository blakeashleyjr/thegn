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
Keep the prototype acceptance item open until the sanitized smoke-session
observation is recorded on the [THE-2872 Linear epic](https://linear.app/thegn/issue/THE-2872).

1. In Claude Console, create a `self_hosted` environment and generate its
   `ANTHROPIC_ENVIRONMENT_KEY`. Keep it within the poller-side trust boundary,
   including its trusted spawn script; do not put it in the checkout, runner
   image, shell startup files, or agent prompt.
2. Install Anthropic's `ant` CLI in the Sprite. Run
   `ant beta:worker poll --on-work <spawn-script>` as the poller, or use an SDK
   poller that claims work and launches a fresh runner for each session. Do
   not use bare `ant beta:worker poll`: Anthropic documents that this runs the
   poller and session tools in process, with one shared working directory.
   Agent commands can inspect their own environment, so the in-process layout
   does not establish a boundary around the poller's environment key.
3. Before creating any agent session, validate the isolation configuration
   without invoking the session's `bash` tool. Only the poller and its trusted
   spawn script may read `ANTHROPIC_ENVIRONMENT_KEY`. The isolated per-session
   runner must receive only the session credential (`ANTHROPIC_WORK_SECRET`)
   plus non-secret routing values needed by the worker, such as session and
   environment IDs. Do not forward the poller's full environment. Verify
   separate process and mount namespaces, restricted `/proc` visibility,
   runner identity and file permissions, an explicit environment-variable
   allowlist, and that no key file, log, or mount is visible from the runner.
   Mount only the disposable checkout read/write into the runner. Open a
   separate thegn shell pane on
   that same checkout. If any check fails or cannot be established, stop
   before starting an agent.
4. After the preflight passes, create one smoke session targeting the
   self-hosted environment. In that session, confirm the key is absent from
   the tool environment and inaccessible through the process table, `/proc`,
   files, logs, and mounts. Report only pass/fail results; never print
   credential values. Ask the agent to edit a tracked file in the shared
   checkout. From the separate thegn pane, verify the same edit and record
   sanitized evidence such as the file path, diff summary, and checksum.
5. Stop the poller and runner. Verify the environment key is absent from
   checkout files and captured output. Rotate it if any boundary check fails
   or suggests exposure.

This is a reproducible experiment design, not a run report. The current lane
has no Anthropic Console environment/key or connected Sprites account to run
it, so no live worker or shared-file observation is claimed. The prototype
acceptance item remains open until the smoke session produces that evidence.

## Environment-key custody and responsibility

Anthropic says the environment key is generated in Claude Console and
authorizes polling one environment's queue and submitting results. The
poller and its trusted spawn script keep this key inside their trust boundary.
For a per-session runner, forward the work item's `ANTHROPIC_WORK_SECRET` and
required non-secret routing values, not the environment key or the poller's
full environment. Anthropic recommends a secrets manager rather than image or
environment files and puts key storage, rotation, egress policy, worker
hardening, and untrusted workload isolation on the self-host operator.
Validate this separation before starting an agent, then confirm it in the
smoke session without printing credentials.

## Capability tradeoffs

Self-hosted environments do not accept `file` or `github_repository` session
resources, do not discover repository skills, do not provide vault-backed
environment-variable credentials, and do not include the cloud sandbox's
preinstalled runtimes and packages. Input files and repository checkout must
be staged by the operator. A self-hosted worker supports `memory_store` only
through the worker/SDK path; this prototype should avoid depending on it.

## Cost model

The spike keeps the Managed Agents service at Anthropic and uses a
`self_hosted` sandbox; it does not use the separate self-hosted Managed Agents
service, where the customer hosts the service itself as well. The published
pricing page lists $0.08 USD per running session-hour for Claude Managed
Agents, but says to contact the account team for self-hosted Managed Agents
service pricing. It does not clearly establish the applicable runtime rate
for this self-hosted sandbox configuration, so treat that rate as unverified
until Anthropic confirms it. Model-token charges also need to be confirmed for
the account and setup. See [Anthropic pricing](https://platform.claude.com/docs/en/about-claude/pricing#claude-managed-agents-pricing)
and [Anthropic hosting options](https://platform.claude.com/docs/en/managed-agents/self-hosted).

Sprites lists $0.0385 per CPU-hour and $0.021875 per GB-hour of actual memory,
plus hot or cold storage at $0.000683 or $0.000027 per GB-hour. The plan uses
an always-on poller, and a running poller/session can keep its Sprite awake
between agent sessions; include those available-worker CPU, memory, and
storage hours in the estimate. At the sample average workload of 0.6 CPU and
1.5 GB RAM, one active Sprite hour is about $0.056 for CPU and memory, plus
storage. See [Sprites idle detection](https://docs.fly.io/sprites/working-with-sprites#idle-detection).
Actual Sprite usage is workload dependent. A webhook-triggered poller could
reduce idle availability cost, but is outside this prototype's always-on
polling setup.

## Decision

**Provisional no-go for a productized thegn mode; go only for the contained
one-session proof above.** The available evidence is Anthropic's documented
poller/per-session split and Sprites' shared persistent filesystem and
availability pricing. No live proof currently demonstrates key isolation or
shared-file visibility, and the applicable Anthropic rate is unverified.
Reconsider a mode only after the Linear epic records sanitized live evidence
for both isolation and shared-file visibility, plus confirmed pricing and
access. The product advantage is thegn's already-supported interactive
Sprites worktree and local toolchain; the model loop remains at Anthropic.

This recommendation is provisional pending the smoke test and account pricing.
Record the final go/no-go decision and its evidence on the
[THE-2872 Linear epic](https://linear.app/thegn/issue/THE-2872); keep the
prototype acceptance item open until the live observation is attached.

## Sources

- [Anthropic: self-hosted sandboxes quickstart](https://platform.claude.com/docs/en/managed-agents/self-hosted-sandboxes)
- [Anthropic: deploy self-hosted workers](https://platform.claude.com/docs/en/managed-agents/self-hosted-sandboxes-workers)
- [Anthropic: run one sandbox per session](https://platform.claude.com/docs/en/managed-agents/self-hosted-sandboxes-per-session)
- [Anthropic: self-hosted Claude Managed Agents](https://platform.claude.com/docs/en/managed-agents/self-hosted)
- [Anthropic: choosing an environment](https://platform.claude.com/docs/en/managed-agents/choosing-an-environment)
- [Anthropic: self-hosted sandbox security model](https://platform.claude.com/docs/en/managed-agents/self-hosted-sandboxes-security)
- [Anthropic: Claude Managed Agents pricing](https://platform.claude.com/docs/en/about-claude/pricing#claude-managed-agents-pricing)
- [Fly.io: Sprites pricing](https://fly.io/sprites/)
- [Fly.io: Sprites idle detection](https://docs.fly.io/sprites/working-with-sprites#idle-detection)
