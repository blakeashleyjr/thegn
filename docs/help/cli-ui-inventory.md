---
id: cli-ui-inventory
title: CLI and UI operation inventory
order: 91
---

# CLI and UI operation inventory

This inventory records CLI paths that currently have a direct native UI
equivalent and separates transport and machine entry points from user tasks.
The Clap command tree in `crates/thegn-host/src/main.rs` and its `cmd/`
subcommands remain the source of truth for the complete command grammar.

## Mapped operator commands

| CLI path and arguments                                                                                                                                                                                  | UI route                                              | Notes                                                                                        |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------- | -------------------------------------------------------------------------------------------- |
| `thegn ci runs [--worktree PATH] [--branch BRANCH] [--limit N] [--json]`                                                                                                                                | **Open checks and CI logs** (`open-ci`)               | The panel uses the selected worktree context.                                                |
| `thegn merge list [--json]`                                                                                                                                                                             | **Merge queue** (`open-merge-queue`)                  | The row is exposed when `[merge_queue].enabled`.                                             |
| `thegn wt diff [--worktree PATH] [--json]`, legacy `thegn diff`                                                                                                                                         | **Open git diff** (`show-diff`)                       | The UI uses the focused worktree.                                                            |
| `thegn search PATTERN [--regex] [--case] [--word] [--glob GLOB] [--exclude GLOB] [--hidden] [--no-ignore] [--structural] [--lang LANG] [--replace TEMPLATE] [--apply] [--json] [--max N] [--path PATH]` | **Search & Replace** (`search-replace-open`)          | The action opens the guarded search surface; edits still require its preview and apply flow. |
| `thegn pr status                                                                                                                                                                                        | open [--worktree PATH]`                               | **Pull request details** (`gui-open-pr`)                                                     | Native GUI route; the TUI parity action remains in the `add-native-client` action-route ledger. |
| `thegn setup`                                                                                                                                                                                           | **Setup wizard** (`setup-wizard`)                     | Uses the existing setup flow.                                                                |
| `thegn usage [--json] [--tokens]`                                                                                                                                                                       | **AI account usage** (`open-usage`)                   | Read-only report.                                                                            |
| `thegn inbox list [--account ACCOUNT] [--unread] [--json]`                                                                                                                                              | **Notifications: the inbox** (`toggle-notifications`) | Native GUI route; inbox list/query parity remains in the native-client action-route ledger.  |

The palette stores these command spellings as hidden search terms. Invocation
continues through the registered action, so the CLI does not become a second
UI dispatch route.

## Remaining visible command roots

The inventory regression test derives the visible root commands from Clap and
requires every root to be classified here. The paths below are routed to
existing screens or workflows; their individual subcommands and flags remain
listed in the embedded CLI reference (`thegn help cli`).

| Command roots                                                | UI location or workflow                                        |
| ------------------------------------------------------------ | -------------------------------------------------------------- |
| `agent`, `attach`, `serve`                                   | Agent/session sidebar and native-client attach/setup surfaces. |
| `ci`, `issue`, `pr`, `inbox`, `notify`                       | CI, PR/issues, inbox, and notification panels.                 |
| `config`, `env`, `host`, `mcp`, `plugin`, `program`, `zone`  | Settings, setup, workspace, and assignment flows.              |
| `forward`, `share`                                           | Shares and port-forwards panel.                                |
| `integrate`, `land`, `merge`                                 | Merge-queue and branch landing workflows.                      |
| `keys`, `lead`, `search`, `setup`, `theme`, `usage`, `voice` | Keymap, Lead, search, setup, theme, usage, and voice surfaces. |
| `open`, `repo`, `wt`                                         | Workspace sidebar, repo switcher, and worktree actions.        |

## CLI-only visible roots

These commands remain available for scripts, automation, support, or
specialized administration and have no general-purpose palette action. The
named UI entry points below cover the related user workflow when one exists.

| Command roots                                                                                              | Reason / related user workflow                                                                                                                     |
| ---------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| `api`, `events`, `session`, `views`                                                                        | Capability or daemon protocol clients for scripts and integrations; interactive users use typed UI actions and views.                              |
| `automations`, `autopilot`, `dispatch`, `supervise`                                                        | Rule authoring, orchestration, and pipeline operations; the UI exposes status/board views, while mutation and dry-run controls remain CLI-managed. |
| `completions`                                                                                              | Installs shell completion integration outside the running UI.                                                                                      |
| `db`, `doctor`, `logs`, `map`, `sandbox-argv`, `scrub`                                                     | Diagnostics, maintenance, and source-map tools; no in-app operation is intended.                                                                   |
| `debug`, `job`, `placement`, `proxy`, `release`, `sandbox`, `secret`, `fleet`, `builder`, `worker`, `stop` | Provider, build, credential, and infrastructure administration; these are specialized or policy-sensitive CLI operations.                          |
| `instance`, `browser`                                                                                      | Local installation selection and the pinned agent-browser installer; both run outside the live UI.                                                 |
| `pair`                                                                                                     | Manages pairing credentials; the native client owns the interactive pairing and approval screens.                                                  |
| `kaneo`                                                                                                    | External task-provider CLI; no native task-board surface is currently registered.                                                                  |

## Internal and machine-oriented entry points

The following top-level paths are transport, scripting, diagnostics, or
headless lifecycle interfaces. They do not represent a single interactive UI
operation; use their named user workflow where one exists.

| CLI path                                                                                                    | User operation or exclusion                                                                                                                                   |
| ----------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `thegn bridge`, `bridge-revtunnel`, `sprite-proxy`, `vps-ssh`, `machine0-ssh`, `sprite-exec`, `vercel-exec` | Provider transport subprocesses launched by sandbox panes and control-plane reads.                                                                            |
| `thegn daemon [start\|status\|restart\|stop]`                                                               | Pane-daemon lifecycle used by attach/serve; not a user workspace action.                                                                                      |
| `thegn session …`, `events …`, `views …`                                                                    | Local daemon protocol and stream clients. Use Attach, the sidebar, and the relevant panels for interactive work.                                              |
| `thegn api …`                                                                                               | Generic capability-catalog client for scripts and integrations; user actions use typed capability routes.                                                     |
| `thegn completions SHELL [--static]`                                                                        | Shell integration setup, not an in-app operation.                                                                                                             |
| `thegn sandbox-argv`, `thegn doctor`, `thegn db`, `thegn logs`, `thegn keys`                                | Diagnostics, maintenance, and keymap inspection; available in CLI/help surfaces, with no equivalent mutating UI action.                                       |
| `thegn serve`, `thegn pair …`, `thegn attach [SESSION]`                                                     | Remote-client hosting, pairing credentials, and thin-client attachment workflows. These are provided by native client setup/attach surfaces where applicable. |

Hidden legacy spellings `diff`, `list`, `disk`, `clean`, `repos`, `recent`,
and `repo-trust` remain CLI compatibility aliases of `wt` or `repo` operations;
they are not separate UI actions. Provider-gated paths and the remaining
subcommand argument grammars are defined by the Clap variants and attributes
in `main.rs` and `cmd/`. The native-client action-route ledger is in
`openspec/changes/add-native-client/action-routes.md`.
