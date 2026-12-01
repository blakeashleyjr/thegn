# CLI to UI discoverability inventory

Clap definitions in [`main.rs`](../crates/thegn-host/src/main.rs) and
[`cmd/`](../crates/thegn-host/src/cmd/) remain authoritative for nested verbs,
argument arity, visible aliases, required/conflicting options and build
features. `command_discoverability::tests::every_public_cli_root_has_a_route_or_explicit_owner`
pins the visible top-level roots against an owner or route. The focused slice
below links worktree create/remove task names to existing typed actions; the
rest of the tree is follow-up work and is not claimed to have CLI parity.

## Mapped slice

| CLI task names | Palette action | Context and behavior |
| --- | --- | --- |
| `wt new` | New worktree (`new-worktree`) | Existing wizard uses the active repo and its normal validation/result flow. |
| `wt rm` | Remove worktree (`close-worktree`) | Existing selected/active worktree context, confirmation and cleanup flow. |

Aliases are search-only `ActionSpec` keywords. Palette selection resolves the
registered action key; it does not invoke the CLI. The discoverability test
searches each term through the normal palette matcher and checks that the key
resolves through `Action::from_key`.

## Public root ownership and follow-ups

| Public roots | UI owner / status |
| --- | --- |
| `wt`, `info`, `program`, `map`, `release`, `search`, `config`, `secret`, `proxy`, `zone`, `placement`, `fleet`, `job`, `usage`, `host`, `debug`, `mcp`, `agent`, `skills`, `theme`, `automations`, `issue`, `dispatch`, `supervise`, `kaneo`, `ci` | THE-2525 owns the remaining task-level routes and argument prompts. |
| `repo`, `open` | THE-2509 owns clone/connect-root parity; THE-2525 owns other CLI leaves. |
| `land`, `integrate`, `merge` | THE-2510 owns integrate/merge-queue parity; THE-2525 owns uncovered leaves. |
| `pr` | THE-2514 owns PR queue/review parity. |
| `env`, `sandbox` | THE-2507 owns environment and sandbox parity. |
| `plugin` | THE-2520 owns plugin draft/request parity; THE-2525 owns uncovered leaves. |
| `notify` | THE-2511 owns notifications parity. |
| `share`, `forward` | THE-2518 owns share/preview parity. |
| `voice` | THE-2519 owns voice parity. |
| `setup` | THE-2512 owns setup parity. |
| `logs`, `keys`, `doctor` | THE-2536 owns System diagnostics, keybindings and logs parity. |
| `serve`, `session`, `attach`, `pair` | THE-2524 owns Connections-specific flows. |
| `api` | Internal capability-catalog client; user operations belong to their catalog-backed UI flows. |
| `events` | Internal event-stream transport. |
| `sandbox-argv` | Machine diagnostic that prints a resolved provider invocation. |
| `db` | State maintenance operation; not a routine UI task. |
| `completions` | Shell integration setup. |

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

The remaining public roots in the pinned root table are currently classified
as owner-backed follow-ups. A later inventory increment must expand the live
Clap tree into individual leaf paths and arguments, register task aliases only
when a matching typed UI operation exists, and record argument prompts,
platform-gated variants, transport/internal routes and hidden machine switches.
The current Clap tree gates `serve --iroh-direct` on the `iroh` feature; `pair`
direct-only leaves are nested under `cmd/pair.rs` and must be included in the
leaf-level feature inventory.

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
