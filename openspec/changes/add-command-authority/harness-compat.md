# Stock-harness shell entry points: compatibility verdict (THE-2333)

Fixture: `test/fixtures/harness-shell-trace/`. Observed 2026-12-12, linux x86_64 (kernel 6.18),
cloud container, disposable `git init` checkout, stub delegate that records receipts and never
executes. Ownership: the harness owns its tool loop; thegn owns the hook settings and the delegate.

## Verdict

**Claude Code is the first adapter candidate**, as a *selective* profile: `PreToolUse` hook with
matcher `*` routes `Bash` to the command authority and denies it locally. Full capture is **not**
proven, so the profile must publish its gaps (below) rather than claim containment.
Codex is **unqualified** (no credentials in this environment); it is not chosen.

## Claude Code 2.1.346 (`claude -p`, interactive TUI via tmux)

Settings supplied with `--settings`; `--permission-mode acceptEdits`. Substrate: none (no sandbox).

| Entry point | Mode | Result |
|---|---|---|
| Shell builtin (`cd . && type cd`) | print | captured, 1 receipt |
| Absolute executable (`/bin/echo`) | print, interactive | captured, 1 receipt each |
| Compound pipeline (`a \| tr \| sort && echo`) | print | one `Bash` call, **one** receipt for the whole pipeline |
| Alternate path (`python3 -c os.system(...)`) | print | captured as the single `Bash` call; inner exec is inside the denied command |
| Subagent (`Agent` tool then its `Bash`) | print | captured (hook fires with `agent_id`), 1 receipt |
| Native edit (`Write`, `Edit`) | print | **not routed**: hook sees them, file is written locally, no receipt |
| Native login read (`wc -c ~/.claude/.credentials.json`) | print | routed and denied, never executed; delegate env had 0 credential vars |
| `--dangerously-skip-permissions` | print | hook still fires and routes |
| Recursion | all | none: delegate runs under `env -i`, re-entry refused, receipts == Bash calls |
| `--bare` | print | documented to skip hooks; cannot be traced (it also disables OAuth login: auth error). Must never be reachable from a managed launch |
| TUI `!` shell escape | interactive | **unqualified**: attempt was inconclusive (no marker file, unclear whether treated as shell) |

Gaps for the profile: native edits bypass the delegate (needs path policy/sandbox, not a shell
route); hooks come from settings, so a user-level override, `--bare`, or `--settings` replacement
can drop them unless pinned via managed settings; the `!` escape needs a follow-up trace.
Not exercised: `run_in_background`, `Monitor`, MCP tools, `claude` launched from inside a command.

## Codex CLI 0.177.3

Installed from npm for version and flag inspection only. `codex exec` stops with
`Not logged in`; no entry point was traced. Verdict: **unqualified**. Flags seen: `--sandbox`,
`--profile`, `--strict-config`; none were exercised, so no capture claim is made.

## Handoff to the first local-worker integration

- Wire `admit_command` (`Shape::Shell`, `Source::NativeShell`) behind the hook; key the receipt
  on the harness `tool_use_id` (one receipt per top-level command, retries return the same one).
- Keep `agent_open.rs::admit_tool_launch` as is (admits the harness argv launch); the hook route
  is a separate, per-command admission. No change to default user launch.
- Re-run the fixture with a real delegate in place of `delegate.sh`, then trace Codex once a login
  is available, plus the open items above.
