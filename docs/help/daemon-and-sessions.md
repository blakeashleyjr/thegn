---
id: daemon-and-sessions
title: Daemon & sessions
order: 13
actions: [detach, quit, quit-kill, fork-session]
---

# Daemon & sessions

Your terminals do not belong to the UI. A background **pane daemon** owns
the PTYs, so quitting thegn — or losing the ssh connection it was running
over — leaves the work running. Reattaching resumes the same live screen,
not a replay.

## Detach vs quit

- **Detach** leaves everything running and returns you to your shell.
  Relaunching `thegn` warm-reattaches.
- **Quit** closes the UI. Daemon-backed panes survive; panes that were
  never daemon-backed do not.
- **Quit and kill** ends the sessions too — the explicit "I'm done"
  option.

If a pane cannot use the daemon, it runs in-process and the launch notice
names the redacted reason and says it will not survive closing thegn. If a
saved pane session cannot be reattached, a fresh pane opens and the notice
says its previous process and scrollback were not restored. Each kind of
notice is posted once per run, while the compositor is active.
If the local pane daemon itself dies while thegn is open, thegn starts one
replacement and every affected pane reopens in place with a fresh shell; splits
keep their layout. The processes in the old sessions are gone. The status line
says so once, for example "pane daemon stopped unexpectedly; 2 sessions lost",
with the daemon's exit reason when one was recorded. If the replacement cannot be
started, panes opened in this run continue in-process, and thegn does not try
again until a pane daemon is running. A remote daemon is never restarted this
way.
On the dev channel, a restored remote pane whose SSH-over-WebSocket or
provider exec attach fails and takes another launch path also gets a notice
once per kind per run. It says the pane may not be connected to the remote
environment or session; the notice and log include the redacted reason.

## Control the daemon

thegn starts the daemon when a pane first needs it. To control it yourself:

- `thegn daemon start` starts it in the background, or says it is already
  running.
- `thegn daemon status` shows its pid, version, uptime, live sessions and last
  recorded exit. It exits 1 when none is running. Only an unclean exit is
  recorded, and the next daemon to start clears that record.
- `thegn daemon restart` stops it and starts it again. This ends every session
  it hosts, so it asks first when any are live; `--yes` skips the question, and
  without a terminal it refuses unless you pass `--yes`. Run it from a terminal
  outside thegn. It does not replace a `thegn serve` daemon: restart that
  command instead.

`thegn agent run` starts the daemon if none is running. It refuses, and says
why, when `[daemon] enabled` is false, when `THEGN_NO_DAEMON` is set, or inside
a sandbox. `thegn daemon start` works even with `[daemon] enabled = false`.

`thegn daemon stop` stops every pane daemon this state directory knows about
(registered current and pre-upgrade daemons, the configured socket, and a live
legacy socket), skips sockets that belong to another state directory, waits
for each to stop answering, and exits non-zero naming any that are still
running. A listener or the registry it cannot check before the stop deadline
is reported as unknown and makes the command exit non-zero naming it. It prints
"no thegn pane daemon is running" only when every listener was checked and none
is running. A listener whose health check fails without proving the socket is
gone is reported as unverified, makes `thegn daemon stop` exit non-zero naming
it, and is not reported as stopped.

thegn only talks to a registered daemon endpoint that is an absolute unix
socket path owned by you. Any other registry entry, including a relative path,
URL, regular file, symlink, or another user's socket, is ignored. The daemon
behind an accepted socket is still confirmed by its health check before thegn
trusts it.

When starting a pane daemon, thegn checks a configured socket first, then
checks registered daemon endpoints, skipping any duplicate address. Registered
endpoints share a 5-second check budget; if an endpoint is still unchecked when
that budget expires, thegn does not start another daemon and names the
unchecked endpoints, suggesting a retry or `thegn daemon stop`. A listener
whose health check fails without proving the socket is gone is reported as
unverified and prevents thegn from starting another daemon beside it.

A starting daemon reads at most the 256 newest rows for its state directory
and its pre-upgrade scope. If that older scope is larger, startup removes dead
rows among the checked batch and checks again. If rows remain unchecked, it
refuses to start and asks you to retry so the next batch can be swept; stop
any old daemon that is still running.

Every daemon records its start and its exit in
`daemon-lifecycle.jsonl` in the state directory, whatever `[log]` says.
An exit record gives the reason (`rpc`, `idle`, `sigterm`, `sigint` or `error`), the live session count and the uptime.
When a start finds a registered daemon whose process is gone, it records that the daemon vanished without teardown, with its last heartbeat.
If a client is still running when the daemon it spawned exits non-zero or on a signal, it records that status too.
The file is rotated to one backup at 64 KiB.
`thegn doctor` prints the most recent exit as `last exit`.

After starting a pane daemon, thegn waits up to 3 seconds for it to answer and
reports an error if it does not. A daemon that cannot acquire its control-socket
lock gives up after 5 seconds instead of waiting indefinitely.
On Unix, while holding the lock, a starting daemon probes an existing control
socket for up to 5 seconds. A responding socket or full backlog means a daemon
is running; only a refused connection is removed as stale. A timeout or other
probe error stops startup with an error naming the socket.

When the UI exits, in-flight custom git commands, CI refreshes, and CI rerun or
cancel actions are cancelled. Thegn waits up to two seconds for them before
exiting; work still running after that is logged. A CI action requested while
thegn is quitting is not started.

The status bar's daemon chip shows whether the focused pane is
daemon-backed; select it for the full session rollup. See [[bars]].

## Live sessions from any shell

Scripts that use `api call sessions.open` should confirm the returned id with `thegn session list`. When an open requests a security-relevant field such as `secret_env_file_path`, the client requires the daemon to echo it in `honoured`; a daemon that predates the field is refused with `daemon-skew` and the fresh session is killed rather than reported as established. Over a remote connection the server refuses `secret_env_file_path`, because it names a file on the server, and ignores `already_capped`: a raw command gets the server's own CPU cap even when it is written to look capped already. As with any session, there is no cap when `[sandbox.limits]` turns it off or the server has no way to apply one.

`thegn session list` shows what the daemon is holding. Each row has an id
the other verbs take:

In JSON rows, live agent panes include `agent: true` and their current
`state` (`blocked`, `working`, `done`, or `idle`). Shell panes omit both
fields; finished rows use `final_state` instead of `state`.

| Command                                         | What it does                                                                                        |
| ----------------------------------------------- | --------------------------------------------------------------------------------------------------- |
| `thegn session list`                            | every live session (`--json` for scripts)                                                           |
| `thegn attach [id]`                             | grab one interactively; `Ctrl-\` detaches                                                           |
| `thegn session attach --session <id>`           | stream its output to stdout                                                                         |
| `thegn session snapshot --session <id>`         | dump its current screen (`--text` for plain rows, `--json` for geometry + ANSI)                     |
| `thegn session send --session <id> <text>`      | type into it (`--enter` to run)                                                                     |
| `thegn session send --session <id> --key <KEY>` | press named keys (repeatable); `--paste` pastes text instead                                        |
| `thegn session wait --session <id>`             | block until `exited`, `idle`, `blocked`, `done`, `match:<regex>`, `screen:<regex>` or `stable:<ms>` |
| `thegn session fork <id>`                       | start a new daemon session from a live session; `--tab` places it in a new tab                      |
| `thegn session record <id>`                     | record its output to a `.cast` file; `--stop` finalizes, `--status` reports                         |

`session open` prints an id only for a session the daemon holds: it confirms
the id against the session list first (one extra round trip). A stage-launch
replay whose session the daemon no longer knows is refused as a conflict rather
than answered with the stale id. `session attach` exits non-zero when the
session vanished; it exits zero only after seeing the session exit, or when the
daemon lists it as exited.

`session snapshot`, `session attach`, and `session wait` accept the id either positionally or with `--session`.

Control API clients can attach as observers with read scope. Observer streams
are read-only: input, paste and resize are refused, while interactive attach
continues to require write scope.

Session output replaces terminal control and invisible formatting characters
in ids, programs, worktree paths, and fork sources with U+FFFD. `--json` escapes
those characters as `\uXXXX`, preserving parsed values and the layout of clean
output.

## Recording a session

`thegn session record <id>` starts a server-side asciicast recording of one
session's output. Because the **daemon** owns it (not the UI), it keeps
recording while every client is detached — exactly when an unattended agent
session is most worth capturing. `--stop` reports `stopping` until the writer
confirms; run status again. A finish taking over 2 seconds reports truncated
with `recording finalization timed out; writer may still be flushing`. If the
writer completes late while the session lives, status is updated with the real
result. With neither flag the command reports status. The control verb is
`sessions.record` (HTTP/CLI only — never MCP or plugins, so an agent
can't silently bug another session), and it needs a **write**-scoped token.

Recordings are terminal output and can contain whatever secrets a tool printed,
so files are written `0600` under a `0700` directory (`[recording] dir`, default
`$XDG_STATE_HOME/thegn/recordings`; a leading `~` or `~/` expands to `$HOME`,
with the rest kept under it), the API returns only the path — never the
contents — and a `[recording] max_bytes` cap finalizes a valid file instead of
filling the disk. A leading `~` in `[recording] dir` expands against your real
absolute home (a suffix like `~//tmp` stays under home), and when no usable
home is available the default recordings directory is used instead. When the
recording writer falls behind and its queue or the
shared in-flight byte budget is full, recording drops output into marked gaps;
status reports how many bytes were dropped. This is separate from the
client-side whole-UI recorder (`Ctrl-Alt-r`) and from per-pane time-travel
replay.

Over the control API the same daemon also answers `GET /v1/worktrees` — the
worktrees registered with thegn (path, branch, repo root, location) — so a
thin client can list what it may open before calling `/v1/worktrees/open`.

`thegn attach` with no argument lists live sessions to pick from. It normally uses
the local unix socket. When both `THEGN_CONTROL_ADDR` and
`THEGN_CONTROL_TOKEN` are set, it uses that scoped bearer-authenticated TCP
endpoint instead.

`session wait` is the one built for scripting: it exits 0 on match, 2 on
timeout, and 1 if there is no daemon, so a shell script can drive a long
build and block on it.

### Driving a full-screen program

`session send` types text. To press keys, use `--key` (repeatable, at most 64
per call): `thegn session send --session <id> --key esc --key ctrl+c`. A name
is one of `up down left right home end pgup pgdn insert delete esc enter tab
backspace space` or `f1`…`f12`, or a single character. A single letter is a
valid key name and its case is kept, so `G` is not `g`. Names are
case-insensitive. Modifiers are `ctrl+`, `alt+`, `shift+` or `C-`, `M-`, `S-`,
and combine (`ctrl+alt+x`). The keys are encoded the way the TUI itself would,
using the pane's cursor-key mode, read from a snapshot taken just before. A
refused key name is not echoed back.

`--paste` sends the text as a paste: wrapped in the bracketed-paste markers
when the pane asked for them, plain otherwise. Text containing the end marker
(in either its ESC or 8-bit CSI spelling) is refused in both modes. In
bracketed mode the shared paste sanitizer also removes complete `ESC[200~`
start markers and every escape and other control character except tab, newline
and carriage return before wrapping; unbracketed paste of other text is left
raw. `--paste` needs text and cannot be combined with `--key`.

A send waits while you are typing in the pane. When keys you typed have no
Enter after them, `session send` holds until the pane has been quiet for 3
seconds, or 60 seconds have passed since the send was first held, whichever
comes first. An idle pane takes the send at once. The daemon logs one line when
it holds a send. Keys you type in an attached window count toward the draft;
text sent by `session send` or another program does not. Configure the quiet
period with `[daemon] input_hold_quiet_secs` and the maximum wait with
`[daemon] input_hold_cap_secs` (up to 240 seconds, within the control client's
long request deadline).

`session snapshot --json` reports `seq`, `rows`, `cols`, the base64 ANSI, and
the pane's `cursor` (`row`, `col`), `alt_screen`, `app_cursor` and
`bracketed_paste`. It also reports `mouse` (`none`, `press`, `press_release`,
`button_motion` or `any_motion`), `sgr_mouse` (whether the app asked for SGR
mouse encoding) and `title` (the window title the app set, with control
characters removed; `null` when none). A snapshot saved before these fields
existed still reads, with the defaults `none`, `false` and no title.

`session wait --until` also takes `screen:<regex>`, which matches the rendered
screen text, and `stable:<ms>`, which holds once the snapshot `seq` has been
unchanged for that long. The client polls every 100 ms; there is no daemon
change. Both end when the session exits, as the daemon's own `exited` wait does.

Who may type is unchanged. The CLI uses the daemon's control socket, or
`THEGN_CONTROL_ADDR` with `THEGN_CONTROL_TOKEN`, and the daemon applies that
token's scope and confinement. A Lead token is still refused anything but
plain text plus Enter, so named keys cannot work for a Lead.

`session fork` starts a fresh PTY from a live daemon session. It preserves the
launch recipe and reports the parent in `forked_from`; it never clones the
source process or screen. `--scrollback` gives the child a bounded,
owner-only handoff file, `--tab` adopts it in a new tab, and
`--fork-worktree` creates a separate worktree before launching (it cannot be
combined with `--worktree`). `--cwd` must be an absolute path. Exited sessions
must be reopened with `session open`; native agent conversations can also be
forked by supplying their recorded harness id. If a UI fork cannot reach the
daemon or the daemon refuses it, the compositor shows the failure in an alert
toast.

## Moving a session to another profile

`thegn --profile <source> session move <worktree> --to-profile <target>` is an
admin-only host operation for moving one exact stored worktree path. The
target profile must already exist and is opened by path only; its config and
credential environment are never loaded into the source process. The git
worktree directory, branch, and git objects stay where they are.

The persisted worktree registration, every matching current group and tab,
the sidebar collapse and pin marks, and the dispatch ledger (including notes)
are imported. The sidebar marks live in each profile's `client-prefs.json`:
they are merged into the target's file once the target rows are confirmed (the
source's copies are removed after its rows are), and are left where they are,
with a warning in the audit, when the target profile has a running instance,
because that instance would rewrite its file over the merge. Active dispatch rows (queued, spawning, running, waiting for a
human, or PR open) arrive as `abandoned` with a `migrated while <status>: not
resumed` note. Every row's artifact and chunk paths are dropped, so work is
neither resumed nor re-dispatched under the target profile. Current layout groups/tabs are moved;
named global layouts, caches, active transports, and whole-session focus are
not. By default, pane relaunch commands, scrollback, dispatch reports,
free-form notes, and note rows are not moved; parked rows keep only the
migration prefix. `--include-history` carries them unchanged into the target
as plain text that may contain anything a tool printed. These values are
omitted from human and JSON audit output. Thegn never reads or copies
credentials, tokens, identities, accounts, pairings, or profile configuration;
content history crosses only with `--include-history`.
Pane working directories outside the moved worktree are dropped in both modes;
those panes start in the worktree root.

The move is target-first: the target rows are committed and read back under a
sanitized fingerprint before exact source rows are deleted. Dispatch IDs are
fresh in the target, parent links are remapped only within the moved set, and
source daemon/pane IDs are cleared so the target compositor can create fresh
sessions. If a process stops after target confirmation, rerun the command;
the identical import is adopted and only pending source deletion is retried.
That partial result is retryable (exit 2).

Before listing or stopping sessions, `thegn session move` validates every
stored pane-session record. Malformed data refuses the move, including with
`--dry-run`; the error names the group and tab without printing the stored
payload.
The move also refuses bundles over 4 MiB, pane metadata nested more than 32
levels, or JSON objects that repeat a key. These bounds are checked before
sessions are listed or stopped and before the target database is written; the
metadata errors identify the group, tab and field.

The source daemon is optional for a cold move. If live sessions are found for
the exact path, or referenced by its persisted pane/dispatch rows, the move
refuses without `--kill`. With `--kill`, every live source ID is killed and a
second listing must show no survivors before either database is written.
`--dry-run` performs no kill and no database write, and `--json` emits a
redacted audit containing the selected group names, row counts, liveness,
commit/confirmation/deletion state, resume state, and notification status.
It reads changes still held in a profile database's write-ahead log without
writing the database, and refuses with the database path when that log has no
shared-memory index.
After confirmed cleanup, notification through a reachable daemon registered
in the target database is best effort; failure is reported as a warning.

## Closing a session, and the dispatch door

`thegn session close <id>` terminates a session's PTY child. The daemon
keeps a tombstone, so `session list` still shows how it ended
(`exited(?)  last:idle` for a closed session) and `session wait` still answers —
the dedicated verb for what `sessions.kill` reaches generically.

`session list` marks each row with a **liveness token** in the second
column: `live`, or `exited(<code>)` — `exited(?)` when the exit code is
unreapable, with `,done` appended for a finished worker (`exited(0,done)`);
any other final state is a trailing `last:<state>` field. A
supervisor greps a fixed column instead of parsing the whole line;
`--live` filters to non-exited rows before serialization, so a `--live
--json` caller never re-filters. A headless session on a provider sandbox that
lost its remote exec connection (for example the sprite suspended) shows
`cause:remote-exec-lost`; the session reattaches after a dropped connection.

When the daemon reports it, a trailing `output:<age>` field (`5s`, `3m`, `2h`,
`1d`) says how long ago the session last produced PTY output — for exited
rows too — and `--json` gains `last_output_unix_secs`. Old daemons omit it.

`session open --stage <name> --issue <id>` is the pipeline's one-call
dispatch: it renders the stage's prompt template, inserts the roster row,
opens the session headless, and stamps the row with the session id and the
artifact path it printed. An explicit `--prompt` is refused (the template
owns the task). `--stage` **without** `--issue` stays a plain open whose
launch layers the stage's `model` / `env` / `permissions` over the agent —
see [[configuration]]. The roster side (verify a finished row, wait on one,
gate `done`) is [[cli]]'s `dispatch verify` / `dispatch wait` /
`dispatch set-status done`.

For an ad-hoc plain worker, add `--track <issue-id>` to `session open`.
This requires `--worktree` and records a plain, running dispatch row bound to
the opened session, so `dispatch list`, `dispatch wait`, `dispatch verify`,
and the sidebar can see it. An issue that already has an active dispatch row
is refused before the session is opened: the reservation is written first and
the opened session identity is published onto it. If publication fails because
the row moved concurrently, no longer accepts a session, or is already bound
to another session, only the new session is torn down and its own reservation
is failed; a concurrent verdict or competing session binding is preserved.
The refusal names the dispatch row, the validated new session id, and whether
teardown succeeded; if teardown failed, it says the session may still be
running and which row to inspect. A headless worker that exits before
publication completes can outpace the daemon's bounded exit lookup; the row is
then left for reconciliation. `--track` cannot be combined with `--issue` or
`--resume-work`; `--stage` may still layer launch settings onto the plain open.

A plain `session open` can read its prompt from `--brief-file <path>`; repeat
`--vars key=value` to render bindings (without bindings, braces in the file
remain literal). These options are for issue-free opens and are checked before
connecting to the daemon.

Before launching, `session open --stage --issue` fetches the issue once and
writes it to `<worktree>/.thegn/maintenance/issue.json` (atomic, always
overwritten) so the worker and its reviewers read the captured task, never
a stale file. The file is git-ignored only in thegn's own repo; elsewhere it
is untracked unless you ignore it, and a worker's `git add -A` would commit it. If the tracker is unavailable, offline, or
provider `none` and the stage prompt does not read issue fields, the file
holds only the issue reference, `"fetched": false` and an error kind; if the
prompt does read them, the dispatch is refused. A destination that is a
symlink or not a regular file (including a symlinked `.thegn` or
`.thegn/maintenance`) refuses the dispatch before any roster row is claimed.
The final atomic publication can still fail if the path changes concurrently
after admission; the claimed row is then closed `failed` and the refusal names
the reservation.

Opening a configured agent through the daemon, control API, MCP or automation
is refused before launch when its rendered command exceeds 100 KiB. The error
names the command size and limit and asks you to shorten the task prompt; the
prompt is never truncated.

## Running an agent in one command

`thegn agent run` is the spawn-wait-read recipe as one command: open a
headless agent in a worktree, optionally block until it exits, and print what
it said.

When Codex launches inside a confirmed provider VM, thegn disables Codex's
nested command sandbox for that launch; the VM is the command isolation
boundary and thegn's admission and approval policies still apply. Local,
fallback, SSH, Kubernetes, and unconfirmed placements keep the configured
Codex sandbox. Claude's launch settings are unchanged; Claude user settings may
independently enable its bash sandbox. The launch summary reports when the
provider boundary took over.

```sh
thegn agent run --agent codex --worktree ~/wt/fix-login \
  --brief-file brief.md --var issue=THE-42 --track linear:THE-42 --wait
```

- The task comes from `--prompt <text>` or `--brief-file <path>` (exactly
  one; repeat `--var key=value` to render the file's bindings). An empty task
  is refused before the daemon is contacted, as are the `session open`
  preflight refusals (for example a malformed `--track` id).
- The session opens headless and bound to the worktree, through the same path
  as a plain `session open`. It is not adopted into a pane.
- The environment: `--env <name>` pins the worktree to `[env.<name>]` first,
  like `env set` (a worktree carrying a provider location is refused; run
  `thegn env set` on it first). Without `--env`, a worktree that has no env
  selection (no worktree or project `env set`, no repo `env = "…"`) and no
  provider location is pinned to `pipeline` when `[env.pipeline]` is defined; if it is not
  defined, the default resolution applies. A worktree that already selects
  an env keeps it. The pin is noted on stderr.
- `--track <issue-id>` writes the plain dispatch row described above, so
  `dispatch list` and the sidebar see the run. It is optional: ad-hoc runs
  have no issue, and an issue that already has an active dispatch row is
  refused before the session is opened.
- When `THEGN_CONTROL_ADDR` and `THEGN_CONTROL_TOKEN` point at another host's
  daemon (including through a local tunnel), `--track`, `--env` and `--pull` are
  refused: they act on this host's thegn state, which that daemon does not use.
  Run the command on the daemon's host instead. A run without them still opens
  there, but this host does not provision the sandbox or stop its machine.
  `session open --track` is refused the same way.
- Without `--wait`, the command prints the session id (and
  `dispatch <row> tracked`) and returns. `--json` includes `session`, `row`,
  `dispatch_run` and `env`; `dispatch_run` identifies the issue, session, row
  and run generation when tracking is enabled, and `env` is the env this run
  pinned, or `null`.
- With `--wait`, it attaches as an observer and keeps the last 256 KiB of
  output until the session exits. It then prints the tail with escape
  sequences and carriage returns removed: the last 200 non-blank lines. The
  exit code is 0 when the agent exited 0, 1 for any other exit code, and 2
  when `--timeout <secs>` (default 3600) elapses first. On a timeout the
  session is **left running**; the message names it so you can
  `session wait` on it again or `session close` it. `--json` prints
  `session`, `row`, `dispatch_run`, `env`, `status`, `exit_code`,
  `output_tail` and `duration_ms`; `dispatch_run` identifies the issue,
  session, row and run generation when tracking is enabled, and `status` is
  `exited`, `timeout`, `unreachable` or `daemon_lost`. With `--track`, the observed exit closes
  the row too — `dispatch <row> done` after exit 0, `dispatch <row> failed`
  otherwise; a timeout leaves the row running with the session. The close is
  fenced on the run that opened it, so a republished session or a supervisor
  verdict is never overwritten; if a newer verdict owns the row, the output
  says so, and `--json` adds a `row_close` object (`status`, plus a `note`
  whenever the row was not closed).
- When a quota exit is retried on another backend, the tracked row follows the
  retry: it reads `spawning`, without a session, while another backend is chosen
  and opened, then `running` under the new session and run generation, and the
  retry's exit closes it. If the retry cannot be started, the run still finishes
  as usual: the row is closed `failed`, and `--pull` and the machine stop still
  happen. The output then reports the first session, and `--json` adds
  `retry_error`. A `dispatch set-status` made meanwhile stands, and the retry is
  not started or is stopped. If the connection to the retry is lost, the run
  keeps waiting for its exit until `--timeout`.
- If the observer loses its stream, `--wait` reattaches with a growing delay
  (up to 5 seconds) until the same `--timeout`, so a brief drop does not change
  the result. Two outcomes are left, both with exit code 2 and, under `--json`,
  the usual object (`session` and `row` included) plus `error` and `message`:
  - `daemon_lost` means the local daemon process that hosted the session ended,
    and the session stayed missing for 10 seconds. Sessions end with their
    daemon, so the agent did not finish. A tracked row closes `failed`, `--pull`
    still runs, and the machine is stopped unless a live session uses the worktree.
  - `unreachable` means the daemon could not be reached by the deadline, refused
    the token, or did not list the session for 10 seconds although it is not
    known to have ended. A remote daemon is never reported as lost. The session
    may still be running, so the row stays running and the machine is stopped
    once the session exits.
- If the bounded tail contains a failed Codex command event with the complete
  bubblewrap capability bootstrap diagnostic, `--wait` prints a warning that
  task completion is unverified even when the harness exits 0. `--json` adds
  `sandbox_warning`; successful commands, partial `bwrap` mentions, quoted
  agent prose and unrelated command failures do not trigger it. The observed
  process exit code remains unchanged.
- If an SSH pane refused to start (for example, the remote host has no
  usable dtach), the agent never ran, so the run counts as failed even when
  the transport reported exit 0: `exit_code` is 125, the command exits 1, a
  tracked row closes `failed`, and `--json` adds `"error": "pane_refused"`
  with the refusal text in `message`.

### Reading a run you did not wait for

Without `--wait`, `agent run` returns the session id and (with `--track`) the
dispatch row. After the agent exits, the daemon's periodic reap (every five
minutes) closes that row `done` on exit 0. Any other exit, or one whose code was
lost to a daemon restart, parks it in `waiting_human` for you to decide;
`thegn dispatch reap --apply` closes an exit-0 row without the wait. Two
commands finish the job later:

- `thegn dispatch wait --row <row>` **blocks** until the run exits.
- `thegn agent result --row <row>` (or `--session <id>`) **reports now**: it
  retries a missing daemon roster entry briefly, then reports without
  waiting. It prints the ANSI-stripped output tail, then
  `[agent result: session <id> <status> <code>]`. `status` is `running`,
  `exited` (with its exit code) or `unknown` (neither the daemon nor an exact
  tracked terminal run has sufficient evidence). `--json` prints
  `{row, session, status, exit_code, output_tail, tail_note}` and, when a
  matching dispatch exists, `dispatch_evidence` with its issue, session and
  run generation; `output_tail` is `null` with a `tail_note` when no output
  could be read.
  Exit codes: 0 when the agent exited 0, 1 for another exit code, 3 while it
  is still running, 2 when the session is unknown or no daemon answers
  (retryable). `--row` and `--session` are mutually exclusive; give one.

## Serving thin clients

### Watching the event feed

`thegn events tail` is the CLI reference client for the daemon's live event
feed. It waits on the existing subscription stream rather than polling:

```sh
thegn events tail --kinds activity,exit
thegn events tail --session "$SESSION" --signal-lag --json
```

`--kinds` and `--session` use the control API's bounded observer-filter
vocabulary: `activity`, `lease`, `pairing`, `sessions`, and `exit`.
Pane `snapshot` and `delta` frames belong only to an authenticated session
attach and are rejected as observer filters. `hello` is the mandatory first
frame on WebSocket, SSE, and CLI subscriptions rather than a filter;
`lagged` is controlled by `--signal-lag`. That flag makes
dropped frames visible as a `lagged` frame with a count; without it, legacy
consumers retain silent skip behavior. JSON output is NDJSON, one canonical
frame per line.

`thegn events layout <session>` subscribes to the scoped semantic model and
revision-ordered layout deltas over WebSocket. Focus stays with each client and
is not broadcast. The route is reserved ahead of daemon model projection and
layout mutation, so it can currently return `unimplemented`.

This feed is ephemeral and has no replay or journal. Bootstrap by listing the
resources you need, subscribing to the applicable observer kinds, and listing
again after a `sessions` change, an opted-in `lagged` frame, or a reconnect.
The initial list and subscription are not atomic: a change can land between
them, so reconcile re-list results idempotently by stable session and worktree
ids. No synthetic snapshot is implied by this feed. Pane attach has a separate
contract: its `hello` is followed by the current emulator `snapshot`, then
ordered live `delta` frames (and a terminal `exit`). The command is read-only
and never interacts with `--allow-session-input`.

The local Unix socket keeps same-user authentication. A remote TCP client must
present the existing bearer token with read scope; filters cannot broaden that
authorization. If no daemon is running, the command reports the concise
recoverable no-daemon error.

`thegn serve` puts the same control API on TCP so a client on another
machine (or another window) can attach.

1. `thegn serve` starts the listener — `127.0.0.1:5380` by default.
2. `thegn pair new --scope read,write` mints a **single-use** pairing URL.
   The code is printed **once**; only its hash is stored. Use
   `--preset tui` instead of `--scope` for a terminal UI client.
3. The client redeems the URL for a token.

When `[serve] health_bind` is set, `thegn serve` opens a second,
unauthenticated listener that serves only `GET /health` and `GET /ready`. It is
isolated from the control API, browser bundle, and pairing routes, so it
cannot expose privileged routes or credentials. `/health` is liveness;
`/ready` returns HTTP 503 unless the state database answers, the control
listeners have started, the daemon is accepting sessions, and any configured
Iroh relay is connected. It also returns 503 if the Iroh control listener stops
while serve is running; serve does not reopen it, so restart serve. While no relay is connected, the response names each
custom relay's host and port. Bind it only on a private interface.

`thegn pair list` shows every pairing, its device kind (`phone`, or `-` for
an ordinary token) and its state; `--json` also reports the device policy and
the peer a device token is bound to. `thegn pair revoke
<id>` revokes one, closes WebSocket event and attach streams with a policy
close within five seconds, terminates SSE event streams, and
rejects attach input as soon as revocation is observed. Expiry has the same
stream termination behavior.
What a paired phone can and cannot do is in [[device-pairing-security]].

A phone sees only sessions and overview worktrees in its allowlist; pid, cwd,
recording paths and fork lineage are hidden.

A device token works only from the Iroh endpoint it is bound to, so a copied
token is refused from any other connection.

> **Read scope is not harmless.** A `read` pairing, including the default link
> `thegn serve` prints, includes the live contents of every terminal: screen,
> scrollback and output, secrets typed or echoed there included. Treat a pairing
> link like a screen-share, mint `read` only for people you would let watch, and
> use `thegn pair revoke` if one leaks.

An attach is either interactive or an observer. An interactive attach needs a
**write**-scoped token: it can type into the session and resize it. An
observer attach needs only **read**. It receives the same `hello`, snapshot and
deltas, but it never resizes the PTY or keeps a detached session's lease open,
and any input or resize it sends is refused with a `no_scope` error frame while
the view carries on. A client that reconnects with the same client id replaces
its earlier subscription; when the earlier connection closes afterwards, it
detaches only its own subscription, so the reconnected view keeps streaming.
Client ids are scoped to the token that chose them, so one pairing cannot
replace or detach another client's attach by guessing its id, and each pairing
(and each session) is limited to a bounded number of attaches.

Over the attach connection, `input` is raw keystrokes. A client that pastes
clipboard text should send it as a `paste` message, which the daemon brackets
and sanitises for the session's current mode; see the control API spec.

> **The native backend is plaintext.** The control plane carries full PTY I/O
> and bearer credentials, so direct mode is loopback-only. For remote access,
> use `[serve] topology = "tls-terminated"` with a same-host TLS proxy, or
> `topology = "tunnel"` with an encrypted tunnel; both require a loopback
> backend plus an explicit `advertise_host`. A non-loopback direct bind is
> refused unless `unsafe_allow_plaintext_non_loopback = true` (or the matching
> CLI flag) is deliberately supplied.

TLS termination owns the public certificate and must proxy HTTP, WebSocket,
and SSE to the same loopback backend. Tunnel mode advertises the endpoint
the client sees at its end of the encrypted tunnel. `thegn doctor` reports the
resolved state and advertised schemes. Encryption never replaces scoped bearer
authorization.

Local unix-socket peers of the same user get implicit admin, so local
verbs need no token; tokens are always required over TCP. Set
`[serve] require_approval = true` to make a redeemed token wait for
`thegn pair approve <id>` — otherwise possession of the pairing URL _is_
the credential.

The local Unix control endpoint is bound to the daemon's effective uid in its
filesystem namespace. Its parent directory is owner-only (`0700`) and its
socket is `0600` in both `[serve] local_admin` modes. Before sending a token,
the client checks the parent and verifies that the connected socket peer has
the same uid; lock acquisition and stale-socket probing are bounded and fail
closed. Sandboxed panes cannot reach the control directory: bwrap hides it,
systemd makes it inaccessible, and container launches that would expose it are
refused. The exception is bwrap `file_access = "all"` or `"host"`, which
exposes it by design (see [[sandboxing]]). This does not distinguish another
same-uid process that can reach the parent: it is the same filesystem
principal, and there is no cryptographic server identity.
For token-only setups (`[serve] local_admin = false`) with a custom
`[daemon] socket`, move the socket into a private subdirectory such as
`$XDG_RUNTIME_DIR/thegn` (the default), or use the default private location.
Keep it out of shared or sandbox-mounted directories. At startup the daemon
tightens a parent you own to `0700`, which removes any other user's access to
that directory, and refuses a symlinked parent or one it cannot chmod or
verify, such as a directory owned by another user. An owned parent that lacks
owner read permission (such as mode `0300`) is still repaired to `0700` through
a pinned no-follow descriptor. A parent that also lacks owner search permission
is refused on macOS rather than chmodded through a pathname; on Linux it is
repaired through the held descriptor's procfs magic link when procfs is
available and refused otherwise. These Unix mode rules are Unix-only; Windows
uses a named pipe secured by its DACL instead, and the Windows client checks
that the pipe's server runs as the same user before it sends a token.
`[daemon] socket` must be an absolute UTF-8 path; the daemon refuses to start
on a relative or non-UTF-8 value and names it.

The receiving binary event decoder limits each event payload to 1 MiB.
Truncated, malformed, and oversized binary messages close that client stream;
an empty binary message has its own protocol error, and the decoder does not
scan hostile bytes for a new frame boundary. This limit applies to binary
event messages received by clients. HTTP JSON request bodies have a separate
body limit and receive HTTP 413 when they exceed it.

## Lifetimes

`[daemon] lease_grace_secs` decides how long a session's PTY stays warm
after the last client detaches. The default is `0`, which means **never
reap** — a detached session lives until you close its pane, kill it, or
the machine restarts. That is what makes "come back tomorrow" work. A
non-zero value reaps on expiry instead for a local pane daemon. `thegn serve`
always keeps detached sessions indefinitely, regardless of this setting.

**After a reboot** the PTYs are gone, so thegn reopens each worktree's
remembered agent in a new pane. If that `[[agents]]` entry has `resume = true`
(the built-in `claude` entry does), the agent resumes its newest session for
that worktree rather than starting cold. See `resume` under Agents in
configuration.

`[daemon] stream_gap_window_secs` (default 600) ends a pane after sustained
attach-stream sequence gaps that keep forcing reconnects and fresh snapshots.
Set it to `0` to keep retrying indefinitely; retries still use increasing
backoff delays.

`[daemon] idle_exit_secs` (default 30 minutes) exits the local pane daemon once
it holds no sessions at all and has no armed automation schedule or headless
producer. An admitted session resets the idle window even if it exits before
the next check. Idle exit checks admission under the same registration locks
used by opens: an open that wins keeps the daemon running; if idle exit closes
admission first, the open gets "daemon is shutting down". A daemon started by
`thegn serve` never idle-exits and does not expire relay session leases. It
continues provider reaping, measurement scans, and reminder evaluation without
a UI attached.

The queues keep moving without a UI too. Every daemon sweeps merged worktrees
past their grace period on its maintenance pass (`thegn help merge-queue`),
and a `thegn serve` daemon drives an enabled PR queue on its own, without
`[daemon] headless_producers` (`thegn help pr-queue`). A merge-queue drain the
daemon runs (`merge.drain`) writes each transition to the queue row and the
outcome to the notification inbox, so it finishes with nobody attached and a
client that connects later sees where it got to.

## Turning it off

`[daemon] enabled = false` runs every pane in-process, the way a plain
multiplexer would; `THEGN_NO_DAEMON=1` does it for a single run.

> Disabling the daemon **while daemon-backed panes are persisted stops
> those sessions** on the next launch: each pane respawns without the
> daemon and its orphaned copy is killed rather than left running
> invisibly.

See also [[configuration]] for where these keys live, and
[[workspaces-and-worktrees]] for how sessions map onto worktrees.

Pane applications cannot read the outer clipboard with OSC 52. Pane writes are
denied by default; setting `[clipboard] allow_pane_writes = true` opts in to
letting pane output change the outer clipboard. Host copy actions still send
their own OSC 52 write after an explicit copy gesture.

## State database cleanup

`thegn db tidy` previews cleanup of worktree rows whose repository path is
empty, whose local folder is definitely absent, and which have no active
dispatch. Rows with recorded remote locations or failed folder lookups are
preserved. It also lists
old `live-backup-*` directories and pre-migration database copies with their
sizes, keeping the newest copy of each kind. Add `--apply` to remove the listed
items; `--json` prints a machine-readable report. Cleanup takes the database
maintenance lock and leaves the live database and its WAL/SHM files alone.

See [[cli]] for the `thegn db vacuum` maintenance command.
