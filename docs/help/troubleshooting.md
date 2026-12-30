---
id: troubleshooting
title: Troubleshooting
order: 42
---

# Troubleshooting

Start with the symptom you see. For more diagnostics, see [[debugging]].
For provider setup and remote readiness, see [[remote-offload]].

## thegn will not start, says “command not found,” or shows a loader error

**Why:** The GNU archive needs glibc 2.28 or newer; the musl archive works on any
distribution. The archive contains `thegn` only (no `tg` alias), and Git is
required at runtime.

**Do this:** On an older Linux distribution, use the musl archive. Put
`$HOME/.local/bin` on `PATH`; for tarball installs, also put `fzf`, `gum`,
`yazi`, `delta`, and `gdu` on `PATH` for the panes that use them. On macOS,
clear quarantine from a browser-downloaded archive with:

```sh
xattr -dr com.apple.quarantine ./thegn
```

## The screen shows boxes, wrong glyphs, or wrong colours

**Why:** The terminal may not support the glyph or colour mode selected by
thegn.

**Do this:** Run `thegn doctor` and check **Resolved capabilities**. Set
`[theme] glyphs = "ascii"` or `[theme] color = "mono"` in your config if
needed. `NO_COLOR` forces monochrome unless config explicitly sets a colour
mode; `THEGN_THEME_GLYPHS` and `THEGN_THEME_COLOR` override their settings.
See [[terminal-compatibility]].

## Alt/Option chords type symbols on macOS

**Why:** macOS terminals may use Option to compose characters instead of
sending Alt.

**Do this:** Set Option to send Meta/Alt in your terminal. Run `thegn doctor`
for the setting name; the terminal-specific steps are in
[[terminal-compatibility]].

## `Ctrl-1..9` or `Ctrl-Alt-1..9` do nothing

**Why:** These chords need xterm `modifyOtherKeys` level 2, which the terminal
may not report to thegn.

**Do this:** Check the `keyboard` row under **Resolved capabilities** in
`thegn doctor`. In tmux, enable extended keys:

```tmux
set -g extended-keys on
# tmux 3.4+ additionally:
set -as terminal-features '*:extkeys'
```

You can instead rebind the project or pin actions under `[keybinds]`; for
example, `summon-project-1 = "Ctrl Alt q"`. `Alt-1..9` work without this
terminal feature. See [[terminal-compatibility]].

## A key does nothing or a chord does something unexpected

**Why:** The key may not be bound in the current zone, or two bindings may
conflict.

**Do this:** Run `thegn keys list` (or `thegn keys list --zone sidebar`) to
inspect bindings, then `thegn keys validate` to check for conflicts. Press
F1 for help about the focused zone; see [[help]].

## Panes or sessions were lost after quitting or a crash

**Why:** Quit preserves daemon-backed panes, but panes that never used the
daemon do not survive. A saved pane that cannot reattach opens fresh, without
its previous process or scrollback.

**Do this:** Relaunch the UI to reattach a live daemon-backed pane if the
daemon and saved session survive. A fallback may say “could not reattach a
saved pane session”; it opens a fresh pane without the previous process or
scrollback. “Saved session unreachable; reconnecting…” means the daemon did not
answer, for example because the machine is offline: thegn keeps the saved
session and tries again, without opening a fresh shell. Use **Quit and kill**
when you intend to end the sessions. To run panes in-process for one run, set
`THEGN_NO_DAEMON=1`; `[daemon] enabled = false` disables it in config. Crash reports are stored under
`$XDG_STATE_HOME/thegn/crash` and listed by `thegn doctor`. After a crash or
forced kill, the restored active tab may be one switch stale; see the Known
limitations help page.

## A “database schema vNN was written by a newer thegn” message or `DB REFUSED` banner appears

**Why:** An older thegn build is using a database migrated by a newer build.

**Do this:** Reinstall the newer build, run `thegn daemon stop`, then restart
the host and daemon from that build. See the Upgrading and uninstalling help
page.

## A sandboxed pane or agent launch is refused

**Why:** A refusal names its class and gives a one-line remediation. Common
causes include no backend meeting the default isolation floor, `bwrap` or
`systemd-run` missing from thegn's own `PATH`, a configured VPN with
`sealed-tunnel`, or a `sealed` launch that cannot hide `$HOME`. The default
`standard` profile protects integrity, not credentials: `$HOME` stays
readable. The opt-in `sealed` profile hides it; [[sandbox-profiles]] explains how to
choose one per worktree.

**Do this:** Inspect `thegn doctor` and the refusal remediation. On NixOS, the
sandboxing page recommends pinning `backend = "bwrap"`. See [[sandboxing]].

## On WSL2, a sandboxed launch is refused or the daemon will not reattach

**Why:** Ubuntu 24.04 restricts unprivileged user namespaces through AppArmor,
which stops `bwrap` from starting. thegn then refuses the sandboxed launch. A
stale pane daemon from an older build can also stop panes reattaching. The
systemd user manager is not required, but it is needed for the `systemd`
backend and hard CPU caps.

**Do this:** Follow [[wsl2]]: check `bwrap` and the AppArmor sysctl, run
`thegn daemon stop`, and restart thegn. Then run `thegn doctor`.

## A remote session appears stuck after network loss

**Why:** Sprites can retry the same exec after its stream drops; the notice includes “exec stream dropped; reattaching
in”. A sprite pane shows “connection lost; reattaching to session <id>” and retries every 15 s until the sprite answers
or the session is gone. An observer can also drop while the remote session is still running.
Panes attached to a selected remote thegn server keep retrying for the whole outage and reattach the same session when
the server answers. A pane restored during the outage shows “remote host unreachable; retrying until it answers”.

**Do this:** Run `thegn session list`; use `thegn session attach <id>` to observe a session that is still live. In a
sprite pane, wait for the reattach, or press Ctrl-C once the notice offers it and use the `--attach` command it prints.

## A remote agent session reports a lost exec stream

**Why:** The remote stream ended before it could be reattached. The launch notice says “the remote exec stream was lost
and could not be reattached (the sandbox may have suspended); thegn session list shows cause:remote-exec-lost”.

**Do this:** Run `thegn session list` to confirm `cause:remote-exec-lost`. If the pane's last line gives a
`thegn sprite-exec <sprite> --attach <session>` command, the remote process may still be running: run it to reattach.
Otherwise the remote process did not survive. For live
provider listings, use `thegn env reap --provider sprites` or `--provider vercel` as a dry run. Sprites reports
unrecorded instances but never deletes them; delete yours in the Sprites dashboard. Its `--apply` destroys only eligible
recorded, unbound, over-lifetime instances and clears stale ledger records. Vercel's dry run lists controller-tagged
instances absent from the ledger; its `--apply` reaps them. A post-land `kept` notice alone does not establish
eligibility; review the dry run. Doctor's **Remote live readiness** is a local ledger and readiness report, not a live
provider listing; it also reports SSH persistence (`dtach` and `mosh-server`).

## Remote SSH cleanup or provider SSH reports a host-key error

**Why:** Worktree removal attempts bounded SSH cleanup and may report “could not reap remote SSH sessions for <path>:
<error>” when cleanup fails. It can leave processes and sockets under `$HOME/.cache/thegn/dtach/` or
`$XDG_RUNTIME_DIR/thegn/dtach/`. OpenSSH may report “Host key verification failed.” for provider connections using the
VPS SSH shim.

**Do this:** After connectivity returns, check the specific worktree on its host for leftover processes and sockets. VPS
SSH shim provider connections pin host keys per instance under `$XDG_STATE_HOME/thegn/vps/known_hosts.d/`; check the pin
before changing SSH trust. See [[environments]].

## A worktree or repository operation is refused by the merge queue

**Why:** A branch that moved after verification is refused.

**Do this:** Re-enqueue the branch with `thegn merge add` so the queue verifies
the new commits. See [[merge-queue]].

If `thegn integrate` cannot acquire the repository mutation transaction, it
stops before folding. Let the active repository operation finish, then retry;
Ctrl-C also cancels while the fold waits for that transaction.

## thegn is slow or the fans spin

**Why:** The runtime profiler can show wake, rendering, and subsystem activity;
the live LOOP overlay shows a current window.

**Do this:** Set `THEGN_PERF=1` before launching the compositor to enable the
runtime rollup, or open the LOOP overlay in System → Telemetry. See
[[debugging]] for profiling details.

## Reporting a problem

**Why:** A doctor report and a reviewed support archive provide local
diagnostics without requiring a live daemon query.

**Do this:** Run `thegn doctor` or `thegn doctor --json`. To write a local
archive, run `thegn doctor bundle --out FILE`; review the manifest and
extracted files before sharing. Each log contributes at most its final 1 MiB;
invalid UTF-8 is replaced, and a tail beginning inside a private-key block is
redacted through that block's end. A log path that is a symlink or not a
regular file contributes an empty tail, or is omitted when unavailable. Set
`THEGN_LOG=info` to record the startup
waterfall in `$XDG_STATE_HOME/thegn/logs/thegn.log`. See [[debugging]].
