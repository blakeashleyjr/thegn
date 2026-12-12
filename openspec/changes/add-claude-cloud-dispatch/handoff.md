# THE-2854 handoff

## Verification evidence

- The current [routine API reference](https://platform.claude.com/docs/en/api/claude-code/routines-fire)
  documents `POST /v1/claude_code/routines/{trigger_id}/fire`, a required
  `anthropic-version` header, the `text` request field, and the
  `claude_code_session_id` / `claude_code_session_url` response fields. It
  accepts `2023-06-01` and documents 30 fires per routine and 100 per account
  per hour, with `Retry-After` on 429.
- The current [Claude Code cloud-session documentation](https://code.claude.com/docs/en/claude-code-on-the-web#move-tasks-between-terminal-and-cloud)
  documents `--cloud`, `--output-format json`, and the `{ok, session_id, url}`
  success result. It states a `Branch … is not on GitHub` notice may accompany
  a created session, and describes bundle forcing with `CCR_FORCE_BUNDLE`.
- [THE-2850's owner-account verification](https://linear.app/blakeashley/issue/THE-2850/claude-cloud-s0-verify-scriptable-dispatch-on-the-owners-account)
  could not be opened from this environment. The `(2, 1, 0)` minimum version
  remains provisional; the recorded creation stdout and exit status have not
  been checked into hermetic fixtures.

## Fix-pass results

- The CLI adapter now uses an argument handoff through the login shell, checks
  the bundle guard before spawning, removes `CCR_FORCE_BUNDLE` when upload is
  disabled, classifies both bounded streams, and runs in `spawn_blocking`.
- The routine adapter uses typed `SecretRef`, validates the provider URL before
  resolving it, disables redirects, sends the documented body and headers, and
  decodes the documented success fields.
- Golden envelope, URL/redaction/rate-limit, CLI parser/guard, and loopback HTTP
  contract tests were added. No builds or tests were run, per lane instructions.
- The lint ratchet command completed with no `ERROR` lines.
- `python3 scripts/delivery_state.py validate` still reports pre-existing
  archive-window errors and the generated control `Scope` snapshot error. It
  passes the delivery index and issue ordering checks after this change.

## Remaining gates

- Keep this OpenSpec change active until THE-2850 owner-account evidence is
  available and the verified CLI version floor is reflected in the fixture.
- Check in THE-2850's recorded creation stdout, stderr, and exit status as fake
  CLI fixtures. Source tests now cover creation/follow-up argv round-tripping,
  `CLAUDE_CONFIG_DIR`, and version rejection, but remain unexecuted in this lane.
- Run the svc/core focused checks and doc-check on the central runner after the
  no-build lane restriction is lifted.
- Confirm that the Linear project label recorded for THE-2854 matches the
  canonical issue metadata; the project name here follows the adjacent THE-2874
  delivery entry because private Linear metadata was unavailable.
