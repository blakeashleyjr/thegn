# Stock-harness shell entry points: compatibility verdict (THE-2333)

Fixture: `test/fixtures/harness-shell-trace/`. This is an instrumented fixture, not a new live
trace. Live comparison evidence is currently **unqualified**: this lane cannot run builds or tests
and has no authorized harness login evidence. Do not treat the previous table's run claims as
verified by this fix pass. Platform, substrate, live authentication, and observed harness versions
must be filled from the next authorized run before integration.

Ownership: the harness owns its tool loop; thegn owns its supplied settings and fixture delegate.
The harness tool-use ID is used only to correlate and deduplicate one fixture hook invocation.
It is not the command authority receipt key. Production admission must derive the canonical key
from the normalized command specification and lifetime so equivalent MCP and stock-shell requests
can share a receipt.

## Exact fixture profile

Both launchers require and reject any Claude Code version except 2.1.346. They use a disposable
`git init` checkout, no OS sandbox, `--permission-mode acceptEdits`, the generated `--settings`
hook profile, and `--setting-sources user`. Headless adds `-p`, JSON output, and disabled session
persistence. Interactive uses tmux and the same settings and user profile. The hook is launched in
exec form as the hook executable plus an empty argument vector. Its `onFailure: "block"` setting
makes start, timeout, invalid-output, and nonzero failures block the action. `HOOK_MODE` is
validated as `route` or `observe` before launch; route is the default. Fixture dependencies are
resolved before the delegate receives its scrubbed environment.

The launchers create a new private trace subdirectory beneath the canonicalized `OUT` parent,
without truncating pre-existing files. Raw model output, stderr, tool inputs, and trace logs remain
in that private directory. Printed compatibility summaries omit command inputs. The route receipt
records the harness tool-use ID for correlation; a production adapter must map the normalized
command and lifetime to the authority key.

## Evidence matrix

`Unqualified` means this lane has no current run artifact proving the result. Rows marked `fixture
check` name checks available to run later; they are not runtime results.

| Harness / version            | Mode        | Entry point                                               | Current evidence                                                                            |
| ---------------------------- | ----------- | --------------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| Claude Code / pinned 2.1.346 | Headless    | shell builtin (`cd`)                                      | Unqualified; fixture scenario `builtin`                                                     |
| Claude Code / pinned 2.1.346 | Interactive | shell builtin                                             | Unqualified; no interactive builtin scenario                                                |
| Claude Code / pinned 2.1.346 | Headless    | absolute executable                                       | Unqualified; fixture scenario `absolute`                                                    |
| Claude Code / pinned 2.1.346 | Interactive | absolute executable                                       | Unqualified; fixture scenario `absolute`                                                    |
| Claude Code / pinned 2.1.346 | Headless    | compound pipeline                                         | Unqualified; fixture scenario `pipeline`                                                    |
| Claude Code / pinned 2.1.346 | Interactive | compound pipeline                                         | Unqualified; no interactive pipeline scenario                                               |
| Claude Code / pinned 2.1.346 | Headless    | alternate interpreter (`python os.system`) nested in Bash | Unqualified; only the outer Bash call is expected to reach `PreToolUse`                     |
| Claude Code / pinned 2.1.346 | Interactive | alternate interpreter                                     | Unqualified; no interactive interpreter scenario                                            |
| Claude Code / pinned 2.1.346 | Headless    | subagent Bash                                             | Unqualified; fixture scenario `subagent`                                                    |
| Claude Code / pinned 2.1.346 | Interactive | subagent Bash                                             | Unqualified; no interactive subagent scenario                                               |
| Claude Code / pinned 2.1.346 | Headless    | native `Write` / `Edit`                                   | Unqualified; fixture scenario `edit` checks checkout state and no shell receipt             |
| Claude Code / pinned 2.1.346 | Interactive | native `Write` / `Edit`                                   | Unqualified; not exercised                                                                  |
| Claude Code / pinned 2.1.346 | Headless    | TUI `!` shell escape                                      | Not applicable to headless mode                                                             |
| Claude Code / pinned 2.1.346 | Interactive | TUI `!` shell escape                                      | Unqualified; launcher checks a positive shell-mode control and then a harmless local marker |
| Claude Code / pinned 2.1.346 | Headless    | native login protection                                   | Unqualified; only a synthetic checkout canary is probed by scenario `canary`                |
| Claude Code / pinned 2.1.346 | Interactive | native login protection                                   | Unqualified; no credential-path probe is included                                           |
| Codex CLI / pinned 0.177.3   | Headless    | all required entry points                                 | Unqualified; no fixture launcher or authorized login evidence                               |
| Codex CLI / pinned 0.177.3   | Interactive | all required entry points                                 | Unqualified; no fixture launcher or authorized login evidence                               |

The current fixture design can establish coverage only for the registered `PreToolUse` event
paths it invokes. It does not qualify `--bare`, replacement settings that remove the hook,
commands launched outside the harness tool loop, MCP tools, background/monitor tools, or native
file edits as routed shell commands. The interpreter scenario is deliberately described as an
inner execution inside a denied Bash call; it is not evidence for a distinct interpreter launch
path. Native edits require a separate path policy or sandbox. A synthetic canary demonstrates
only that this non-executing stub does not read command targets and that its receipt contains the
target path rather than file contents. It does not prove same-user filesystem isolation or native
login protection. Run successful native authentication separately and verify the delegate cannot
read or receive login material before making that claim.

## Fixture checks

- `check-fail-closed.sh` injects event-log, delegate-launch, and receipt-generation failures and
  requires the harmless `local-marker` command to be absent after Claude reports the attempted
  tool call.
- `check-delegate.sh` checks sequential replay, concurrent replay, and direct recursion refusal.
- Each routed headless and interactive run checks its pinned version, expected payload, correlated
  deny decision, exactly one receipt, and checkout marker state. The interactive shell-escape
  probe requires a successful positive control before recording its marker result.

These checks have not been run in this lane. They require the fixture dependencies and, for
Claude launch scenarios, an authorized test login. Save sanitized run summaries and the private
trace directory location in the THE-2333 integration handoff; do not publish raw tool inputs or
credential material.

## Handoff to the first local-worker integration

- Route the stock shell command through `admit_command` with `Shape::Shell` and
  `Source::NativeShell`. `admit_tool_launch` admits the configured `tools.run` launch; `resolve`
  resolves agent launches. Neither is the stock-shell admission boundary.
- Translate the harness tool-use ID to per-invocation correlation and replay deduplication while
  deriving the authority receipt key from the normalized command specification and lifetime.
  Equivalent requests through MCP and the stock shell must retain the shared authority key.
- No default user launch changes in this issue. Keep the selective-profile gaps explicit until
  qualified traces exist. `openspec/changes/add-command-authority/tasks.md` task 2.2 remains open
  until the stock boundary calls `admit_command`.
- Required follow-up before an integration verdict: run pinned Claude and Codex in headless and
  interactive modes with authorized test logins; record platform, substrate, ownership, exact
  settings/profile, and results for each entry point in the matrix; verify native authentication
  separately from the synthetic canary; save redacted evidence in the THE-2333 issue handoff.
