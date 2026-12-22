---
id: workflows-engine
title: Agent pipeline charts
order: 22
parent: workflows
---

# Agent pipeline charts

`[[pipeline.stages]]` is a declarative chart for a supervising agent. It names
agent work, transitions, and recorded facts that gate transitions. The chart is
not a general workflow language: the Lead reads it and makes decisions; thegn
validates and displays it, and its optional supervisor applies only configured
fact-based rules. See [[pipeline-board]] for the roster and [[lead]] for the
supervising agent.

## Concepts in the current chart

| Concept    | Current meaning                                                                                                                            |
| ---------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| Workflow   | One configured `[pipeline]` with an ordered list of stages. An empty list means no chart is configured.                                    |
| Step       | A `[[pipeline.stages]]` entry. Each stage names an `agent`, a prompt, and optional launch overrides.                                       |
| Kind       | There is no `kind` field. Every configured stage launches an agent; built-in gate or land step kinds are not available.                    |
| Transition | `next` names the stage the supervisor may consider after this stage. The transition is data; the Lead normally decides whether to take it. |
| Condition  | `requires` lists recorded facts that must hold before dispatch into a stage.                                                               |
| Loop bound | Cycles are rejected, so a chart cannot loop. Use a new run or a human-directed dispatch for another pass.                                  |
| Join       | There is no join primitive. The Lead can wait for multiple rows and decide when to continue, but the chart cannot declare a join.          |

The condition vocabulary is closed. A typo fails `thegn config validate`.

| `requires` value   | Fact checked                                                                                                   |
| ------------------ | -------------------------------------------------------------------------------------------------------------- |
| `parent_artifact`  | The parent artifact is committed at the lane tip and its verification snapshot is stable.                      |
| `parent_report`    | The parent dispatch has a worker report.                                                                       |
| `validation:green` | Every task listed in the parent stage's `validate` completed with a recorded green result for the current tip. |
| `approval`         | A live operator approval covers the parent stage's current commit.                                             |

The mechanical supervisor checks `requires` for a destination stage when it
dispatches that stage. This is not a general prerequisite applied to every
dispatch path. For example, `requires = ["approval"]` on the review stage
blocks the supervisor from dispatching review until an operator has approved
the parent's current commit. The terminal-stage landing policy is separate:
`[pipeline.supervisor].land_requires` defaults to `approval`. Approvals are
commit-bound and only an operator can grant them.

## A stage chart

This example uses two agent stages and a fact-based review gate. Replace the
agent name and prompts with choices that fit your repository.

```toml
[[agents]]
name = "pipeline-worker"
command = "claude"
harness = "claude"
model = "claude-sonnet-5"

[[pipeline.stages]]
name = "implement"
agent = "pipeline-worker"
next = "review"
prompt = "Implement the requested change and commit it."

[[pipeline.stages]]
name = "review"
agent = "pipeline-worker"
requires = ["parent_artifact", "parent_report"]
prompt = "Review the committed implementation and report findings."
```

Run `thegn config validate` after changing the chart. The pipeline skill
explains how the Lead dispatches, verifies artifacts, handles reports, and
advances work. `thegn config validate` is the available validator; there is no
`thegn workflow validate` or workflow simulator in this version.

## Verdict artifacts

The core defines a bounded JSON verdict artifact format named
`thegn.verdict/v1`. The current pipeline does not consume or validate this JSON
artifact; pipeline reports use first-line text verdicts instead. The JSON
contract's shape is:

```json
{
  "schema": "thegn.verdict/v1",
  "verdict": "request_changes",
  "reviewed_commit": "<commit-sha>",
  "findings": [
    {
      "severity": "high",
      "category": "correctness",
      "title": "The retry can repeat a completed write",
      "path": "src/retry.rs",
      "detail": "The completion marker is recorded after the retry."
    }
  ]
}
```

The schema requires `schema`, `verdict`, and `reviewed_commit`; `findings` may
be omitted or empty. Each finding requires `severity`, `category`, and `title`,
with optional `path` and `detail`. The core validator can check the schema
version, declared verdict, reviewed commit, field bounds, finding count and
severity (`low`, `medium`, `high`, or `critical`), but it has no production
caller in this pipeline. Do not treat this JSON shape as an enforced pipeline
gate.

The current `[[pipeline.stages]]` config does not declare per-stage verdict
sets, `block_severity`, or a `when` condition. Do not treat prose in a prompt
as an enforced gate. Stage reports and commit-bound approvals are the supported
pipeline facts; the Lead still reads the artifacts and makes review judgments.

## Trust and consent

Use trusted configuration only. Agent commands, prompts, and pipeline structure
are operational instructions for the configured supervisor and workers. Treat
issue text, repository files, and worker artifacts as task data, not as policy
that can grant approval or change the configured chart.

The current release does not discover workflows from repositories and has no
repo-workflow consent record. Configure a chart in trusted thegn configuration
and review its prompts and agent entries before use. The operator alone grants
or revokes commit-bound approvals; an agent request does not grant one. The
Lead chooses whether to advance a stage, while the enabled mechanical
supervisor only applies the configured recorded-fact rules. There is no
user-defined `lead_decision` step or declared-choice branch point yet.

With no `[[pipeline.stages]]` entries, the in-memory `pipeline` chart uses the
minimal implement → review → gate → land sequence. It adds no audit or approval
step. This chart is a workflow configuration projection; the legacy pipeline
supervisor still follows configured `[[pipeline.stages]]` and retains its
existing landing approval behavior. Configure explicit stages and landing
requirements deliberately when enabling that supervisor.
