---
id: troubleshooting
title: Troubleshooting
order: 42
---

# Troubleshooting

Start with the symptom you see. For more diagnostics, see [[debugging]].

## thegn will not start, says “command not found,” or shows a loader error

**Why:** The GNU archive needs glibc 2.28 or newer; the musl archive works on any distribution. The archive contains
`thegn` only (no `tg` alias), and Git is required at runtime.

**Do this:** On an older Linux distribution, use the musl archive. Put `$HOME/.local/bin` on `PATH`; for tarball
installs, also put `fzf`, `gum`, `yazi`, `delta`, and `gdu` on `PATH` for the panes that use them. On macOS, clear
quarantine from a browser-downloaded archive with:

```sh
xattr -dr com.apple.quarantine ./thegn
```

## The screen shows boxes, wrong glyphs, or wrong colours

**Why:** The terminal may not support the glyph or colour mode selected by thegn.

**Do this:** Check `thegn doctor`; set `[theme] glyphs = "ascii"` or `[theme] color = "mono"` if needed. `NO_COLOR`
forces monochrome unless config sets a colour mode; `THEGN_THEME_GLYPHS` sets glyph mode and `THEGN_THEME_COLOR` sets
colour mode. See [[terminal-compatibility]].

## Alt/Option chords type symbols on macOS

**Why:** macOS terminals may use Option to compose characters instead of sending Alt.

**Do this:** Set Option to send Meta/Alt. `thegn doctor` names the setting; see [[terminal-compatibility]] for terminal
steps.

## `Ctrl-1..9` or `Ctrl-Alt-1..9` do nothing

**Why:** These chords need xterm `modifyOtherKeys` level 2.

**Do this:** Check `keyboard` in `thegn doctor`. In tmux, enable extended keys:

```tmux
set -g extended-keys on
# tmux 3.4+ additionally:
set -as terminal-features '*:extkeys'
```

Or rebind project or pin actions under `[keybinds]`; `Alt-1..9` work without this feature. See
[[terminal-compatibility]].

## A key does nothing or a chord does something unexpected

**Why:** The key may be unbound in this zone or conflict with another binding.

**Do this:** Run `thegn keys list` (or `--zone sidebar`) and `thegn keys validate`. Press F1 for focused-zone help; see
[[help]].

## Panes or sessions were lost after quitting or a crash

**Why:** Quit preserves daemon-backed panes, but in-process panes do not survive. A saved pane that cannot reattach
opens fresh, without its process or scrollback.

**Do this:** Relaunch the UI to reattach a live daemon-backed pane if the daemon and saved session survive. A fallback
may say “could not reattach a saved pane session”; it opens a fresh pane without the previous process or scrollback.
Choose **Quit and kill** to end sessions. Set `THEGN_NO_DAEMON=1` for one in-process run, or `[daemon] enabled = false`
in config. `thegn doctor` lists crash reports under `$XDG_STATE_HOME/thegn/crash`. After a crash, the restored active
tab may be one switch stale; see Known limitations.

## A “database schema vNN was written by a newer thegn” message or `DB REFUSED` banner appears

**Why:** An older thegn build is using a database migrated by a newer build.

**Do this:** Reinstall the newer build, run `thegn daemon stop`, then restart the host and daemon from that build. See
the Upgrading and uninstalling help page.

## A sandboxed pane or agent launch is refused

**Why:** Refusals name the class and remediation. Common causes are no backend meeting the isolation floor, missing
`bwrap` or `systemd-run`, a VPN with `sealed-tunnel`, or a `sealed` launch unable to hide `$HOME`. `standard` leaves
home readable; `sealed` hides it. See [[sandbox-profiles]].

**Do this:** Inspect `thegn doctor` and the refusal remediation. On NixOS, the sandboxing page recommends pinning
`backend = "bwrap"`. See [[sandboxing]].

## On WSL2, a sandboxed launch is refused or the daemon will not reattach

**Why:** Ubuntu 24.04 AppArmor can stop `bwrap` user namespaces; an old pane daemon can also stop reattachment. The
systemd user manager is needed only for the `systemd` backend and hard CPU caps.

**Do this:** Follow [[wsl2]]: check `bwrap` and the AppArmor sysctl, run `thegn daemon stop`, and restart thegn. Then
run `thegn doctor`.

## A remote session appears stuck after network loss

**Why:** Sprites can retry the same exec after its stream drops; the notice includes “exec stream dropped; reattaching
in”. An observer can also drop while the remote session is still running.

**Do this:** Run `thegn session list`; use `thegn session attach <id>` to observe a session that is still live.

## A remote agent session reports a lost exec stream

**Why:** The remote stream ended before it could be reattached. The launch notice says “the remote exec stream was lost
and could not be reattached (the sandbox may have suspended); thegn session list shows cause:remote-exec-lost”.

**Do this:** Run `thegn session list` to confirm `cause:remote-exec-lost`; that remote process did not survive. For live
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

**Do this:** Re-enqueue the branch with `thegn merge add` so the queue verifies the new commits. See [[merge-queue]].

If `thegn integrate` cannot acquire the repository mutation transaction, it stops before folding. Let the active
repository operation finish, then retry; Ctrl-C also cancels while the fold waits for that transaction.

## thegn is slow or the fans spin

**Why:** The runtime profiler can show wake, rendering, and subsystem activity; the live LOOP overlay shows a current
window.

**Do this:** Set `THEGN_PERF=1` before launching the compositor to enable the runtime rollup, or open the LOOP overlay
in System → Telemetry. See [[debugging]] for profiling details.

## Reporting a problem

**Why:** Doctor reports local diagnostics without a live daemon query.

**Do this:** Run `thegn doctor` or `thegn doctor --json`. For archives, run `thegn doctor bundle --out FILE` and review
it before sharing. `THEGN_LOG=info` records startup logs. See [[debugging]].
