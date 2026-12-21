# CLI to UI discoverability inventory

Clap definitions in [`main.rs`](../crates/thegn-host/src/main.rs) and
[`cmd/`](../crates/thegn-host/src/cmd/) remain authoritative for nested verbs,
arguments, visible aliases, required/conflicting options and build features.
`command_discoverability::tests::every_public_cli_root_is_classified_for_ui_follow_up`
pins the visible top-level roots so a newly added root requires an explicit
inventory entry. It does not assert that each entry already has a UI route.
The focused slice below links worktree create/remove task names to existing
typed actions; the rest of the tree is follow-up work and is not claimed to
have CLI parity.

## Mapped slice

| CLI task names        | Palette action                                         | Context and behavior                                                                                                                      |
| --------------------- | ------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------- |
| `wt new`              | New worktree (`new-worktree`)                          | Existing wizard uses the active repo and its normal validation/result flow.                                                               |
| `wt new --from-issue` | New worktree from selected issue (`branch-from-issue`) | Uses Issues/My Work selection, existing branch derivation, worktree creation and issue-linking flow; opens Issues when invoked elsewhere. |
| `wt rm`               | Remove worktree (`close-worktree`)                     | Existing selected/active worktree context, confirmation and cleanup flow.                                                                 |

Aliases are search-only `ActionSpec` keywords. Palette selection resolves the
registered action key; it does not invoke the CLI. The discoverability test
searches each term through the normal palette matcher and checks that the key
resolves through `Action::from_key`.

## Public root ownership and follow-ups

| Public roots                                                                                                                                                                                                                                       | UI owner / status                                                                                                                                                                                        |
| -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `wt`, `info`, `program`, `map`, `release`, `search`, `config`, `secret`, `proxy`, `zone`, `placement`, `fleet`, `job`, `usage`, `host`, `debug`, `mcp`, `agent`, `skills`, `theme`, `automations`, `issue`, `dispatch`, `supervise`, `kaneo`, `ci` | THE-2525 owns the remaining task-level routes and argument prompts.                                                                                                                                      |
| `repo`, `open`                                                                                                                                                                                                                                     | THE-2509 owns clone/connect-root parity; THE-2525 owns other CLI leaves.                                                                                                                                 |
| `land`, `integrate`, `merge`                                                                                                                                                                                                                       | THE-2510 owns integrate/merge-queue parity; THE-2525 owns uncovered leaves.                                                                                                                              |
| `pr`                                                                                                                                                                                                                                               | THE-2514 owns PR queue/review parity.                                                                                                                                                                    |
| `env`, `sandbox`                                                                                                                                                                                                                                   | THE-2507 owns environment and sandbox parity.                                                                                                                                                            |
| `plugin`                                                                                                                                                                                                                                           | THE-2520 owns plugin draft/request parity; THE-2525 owns uncovered leaves.                                                                                                                               |
| `notify`                                                                                                                                                                                                                                           | THE-2511 owns notifications parity.                                                                                                                                                                      |
| `share`, `forward`                                                                                                                                                                                                                                 | THE-2518 owns share/preview parity.                                                                                                                                                                      |
| `voice`                                                                                                                                                                                                                                            | THE-2519 owns voice parity.                                                                                                                                                                              |
| `setup`                                                                                                                                                                                                                                            | THE-2512 owns setup parity.                                                                                                                                                                              |
| `logs`, `keys`, `doctor`                                                                                                                                                                                                                           | THE-2536 owns System diagnostics, keybindings and logs parity; current slice maps `keys list/validate/hints` and `logs tail/count` to existing System views. Doctor report and bundle remain open below. |
| `serve`, `session`, `attach`, `pair`                                                                                                                                                                                                               | THE-2524 owns Connections-specific flows.                                                                                                                                                                |
| `api`                                                                                                                                                                                                                                              | Internal capability-catalog client; user operations belong to their catalog-backed UI flows.                                                                                                             |
| `events`                                                                                                                                                                                                                                           | Internal event-stream transport.                                                                                                                                                                         |
| `sandbox-argv`                                                                                                                                                                                                                                     | Machine diagnostic that prints a resolved provider invocation.                                                                                                                                           |
| `db`                                                                                                                                                                                                                                               | State maintenance operation; not a routine UI task.                                                                                                                                                      |
| `completions`                                                                                                                                                                                                                                      | Shell integration setup.                                                                                                                                                                                 |

Related GUI parity tickets: [THE-2507](https://linear.app/thegn/issue/THE-2507)
(environment/sandbox), [THE-2509](https://linear.app/thegn/issue/THE-2509)
(clone/connect roots), [THE-2510](https://linear.app/thegn/issue/THE-2510)
(integrate/merge queue), [THE-2511](https://linear.app/thegn/issue/THE-2511)
(notifications), [THE-2512](https://linear.app/thegn/issue/THE-2512) (setup),
[THE-2514](https://linear.app/thegn/issue/THE-2514) (PR queue/review),
[THE-2518](https://linear.app/thegn/issue/THE-2518) (shares),
[THE-2519](https://linear.app/thegn/issue/THE-2519) (voice),
[THE-2520](https://linear.app/thegn/issue/THE-2520) (plugin drafts/requests),
[THE-2523](https://linear.app/thegn/issue/THE-2523) (shared session/action
model), [THE-2524](https://linear.app/thegn/issue/THE-2524) (Connections), and
[THE-2536](https://linear.app/thegn/issue/THE-2536) (System diagnostics,
keybindings and logs).

The remaining public roots in the pinned root table are owner-backed
follow-ups, not evidence that their commands are searchable or usable in the
UI. Complete the inventory as these bounded follow-ups:

1. Expand every root in `main.rs` and its `cmd/*.rs` module into leaf command
   paths, positional arguments, flags, defaults, conflicts, aliases and
   `cfg`-gated variants. Start with `wt new` and `wt rm`: record the CLI options
   that the existing wizards do not currently expose (for example `--batch`,
   `--program`, `--from-issue`, `--delete-branch` and `--force`) and map each
   option to an equivalent prompt, an existing owner ticket, or an explicit
   internal/machine-only disposition.
2. Add a leaf-level coverage ratchet that fails when a visible leaf or
   platform-gated variant has no UI action, prompt, owner ticket or documented
   internal disposition. Keep service transports, hidden compatibility roots,
   global startup switches and machine-only provider switches in that same
   inventory with their user operation or internal rationale.
3. Exercise representative mapped actions through ordinary mouse and
   keyboard entry points in the TUI and native desktop on macOS, including the
   action's context, authorization, confirmation, result and recovery paths.
   The current palette unit test covers keyboard search and typed-key
   resolution only; it does not perform those UI acceptance checks.

### THE-2536 remaining work

The current `open-keys` and `open-logs` palette actions navigate to the existing
System sections; they do not run CLI commands. Finish THE-2536 by:

1. Adding a System diagnostics entry point for the public `doctor` report. Reuse
   its typed report data and redacted defaults; show platform and active profile
   context and an explicit unavailable/refusal state for missing probes.
2. Adding `doctor bundle` with an explicit destination, confirmation, the
   existing scoped bundle writer, and the resulting path. Do not execute shell
   commands or upload support data.
3. Adding isolated diagnostic fixtures that cover redaction, bounds, platform
   and active-profile context, unavailable probes, and bundle refusal/result.
4. Exercising Keys, Logs, Doctor, and bundle actions through palette and System
   screen entry points on TUI and native macOS; the current unit test covers
   palette matching only.

The current Clap tree gates `serve --iroh-direct` and `serve --iroh-relay` on
the `iroh` feature;
`pair` direct-only leaves are nested under `cmd/pair.rs` and must be included
when the leaf-level feature inventory is added.

## Hidden transport and compatibility entry points

Hidden compatibility roots `diff`, `list`, `disk`, `clean`, `repos`, `recent`
and `repo-trust` remain command-line spellings. `daemon`, `bridge`,
`bridge-revtunnel`, `sprite-proxy`, `vps-ssh`, `machine0-ssh`, `sprite-exec`
and `vercel-exec` are service or provider transport entry points; their user
operations are environment open/attach or session flows owned by the provider
and Connections UI work. Hidden expected-provider/account/instance and
artifact arguments are custody or handoff plumbing, not user tasks. Global
`--config`, `--log-level`, `--set` and `--profile` configure process startup;
they do not have task actions.
