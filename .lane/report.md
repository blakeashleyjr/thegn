Verdict: done

## Fixed
- `crates/thegn-host/src/managed_ssh_rotation.rs` (`run_checked`, `run_sprite_checked`): failure text took `lines().rev().take(3)` and joined it, so the last three output lines appeared newest-first. New `last_lines` keeps order. Test: `tests::last_lines_keeps_original_order` (would fail before: old logic gives "e | d | c"). Unverified compile (cannot build here): `lines[lines.len().saturating_sub(count)..]` is safe for empty input.

## Findings
### `rotate --account` on a key file shared by several accounts strands the other accounts
- Severity: medium
- `managed_ssh_rotation.rs:127-129, 150-156, 193-200`
- `selected` is filtered by account, then grouped by `key_path`. If one key file backs rows of several accounts (the historic "shared" custody noted in `provider_config`), rotating one account promotes the new local pair and deletes the old private key, but the other accounts' instances still authorize only the old key and their custody rows keep the old fingerprint. They lose access.
- Fix: when an account filter is given, either widen each scope to every row sharing the key_path, or refuse with an error naming the other accounts.

### Recovery drops the original error when the primary-key provider cannot be built
- Severity: low
- `managed_ssh_rotation.rs:1117-1122`
- In the `retiring_started` restore loop, `remote.connect(record, &primary_key_path, ...)?` replaces `error` (why restoring via the auxiliary key failed) with the connect error alone.
- Fix: `map_err` the connect error into a message that includes `{error:#}`, like the probe failure branch does.

### Old public key is not checked against the custody fingerprint before deauthorizing
- Severity: medium
- `managed_ssh_rotation.rs:364-367`
- `old_key_id` comes from `<key>.pub` without comparing it with the custody row's `key_fingerprint` (`read_public_matching` exists but is only used in recovery). A stale or edited `.pub` makes the final deauthorize step remove a different key, leaving the real old key authorized on every machine after the local old private key is deleted.
- Fix: use `read_public_matching(key_path, &tracked[0].key_fingerprint, ...)` and fail before generating the replacement.

### Sprite SSH proof has no overall timeout
- Severity: low
- `managed_ssh_rotation.rs:1281-1284`; argv in `agent_ssh.rs:351-371`
- `ConnectTimeout=10` bounds only the TCP/proxy connect. If the proxy stalls after the handshake, `Command::output()` blocks the rotation indefinitely while holding the scope lease. No `ServerAliveInterval`/`ServerAliveCountMax` is set.
- Fix: add ServerAlive options for this proof or wait with a deadline and kill the child.

### Replacement staging pair leaks when key reads fail after generation
- Severity: low
- `managed_ssh_rotation.rs:370-378`
- If reading the new `.pub` or `key_id` fails after `generate_keypair`, the staging pair has no custody row and is left on disk. The next rotation's orphan sweep removes it, so impact is brief.
- Fix: `remove_pair(&staging)` on those error paths.

## Checked
Lease acquisition, scope grouping, orphan sweep and namespace sharing, promote/restore rename rollbacks, recovery forward/backward decisions, `key_id` validation, and the authorize/deauthorize/probe awk scripts all read as sound. The lint ratchet script was NOT run (the shell command was denied approval), so the primary should run it.
