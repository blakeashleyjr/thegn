Verdict: done

## Fixed

- `crates/thegn-host/src/desktop_notify.rs`: the Linux `notify-send` body went to the notification server unescaped. Servers that advertise `body-markup` (GNOME Shell, KDE Plasma, dunst, mako, xfce4-notifyd) parse it as an HTML subset, so a forge-controlled PR title (`PrOpened` body `#N: <title>`), an agent error or a log message could add a clickable `<a href>` link (phishing inside a toast branded "thegn") or `<img>` to the desktop notification. The body is now escaped (`&`, then `<`, then `>`). The summary/title is plain text by spec and is left unchanged. Test: `desktop_notify::tests::notify_send_body_markup_is_escaped`. It fails before the fix, because args[5] carried the raw `<a href=...>`.

## Findings

None that I am confident are real beyond the fix above.

## Checked

`db_task.rs`: shared-connection path keying (matches `thegn_core::db::db_path`), queue caps and critical bypass, panic containment under the mutex, drop/alert/status toast routing (fixed strings or caller text, no secrets seen in the `zone_ui`, `sandbox_profile_ui` or `worktree_delete` callers), the open-failure log (path only), and `persist_latest` keys (`pin_state:<session>`, bounded). The DB file and dir are chmodded 0600/0700 in `Db::open`. `desktop_notify.rs`: the `--` argv terminator and `display_text` control/bidi sanitising on Linux, AppleScript escaping order on macOS (`\` then `"`, after control chars are replaced), base64 transport into PowerShell on Windows, helper ownership, timeout and quarantine, and the single-dispatcher permit. Also read `openspec/specs/notifications/spec.md` and `docs/help/notifications.md`.
