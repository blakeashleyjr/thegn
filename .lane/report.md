Verdict: done

## Fixed
- `crates/thegn-host/src/managed_ssh_rotation.rs` (`run_checked`, `run_sprite_checked`): failure text took `lines().rev().take(3)` and joined it, so the last three output lines appeared newest-first. New `last_lines` keeps order. Test: `tests::last_lines_keeps_original_order` (would fail before: old logic gives "e | d | c").
- Fix pass: `last_lines` now collects `lines().rev().take(count)` into a vector and reverses it. Extraction stays bounded by `count` even for huge unbounded SSH output. The test also asserts that `count == 0` gives an empty string. Not compiled (cannot build here).

## Findings
### Recovery drops the original error when the primary-key provider cannot be built
- Severity: low
- `managed_ssh_rotation.rs:1117-1122`
- In the `retiring_started` restore loop, `remote.connect(record, &primary_key_path, ...)?` replaces `error` (why restoring via the auxiliary key failed) with the connect error alone.
- Fix: `map_err` the connect error into a message that includes `{error:#}`, like the probe failure branch does.

### Old public key is not checked against the custody fingerprint before deauthorizing
- Severity: medium
- `managed_ssh_rotation.rs:364-367`
- `old_key_id` comes from `<key>.pub` without comparing it with the custody rows' `key_fingerprint` (`read_public_matching` exists but is only used in recovery). A stale or edited `.pub` makes the final deauthorize step remove a different key, leaving the real old key authorized on every machine after the local old private key is deleted.
- Fix: compare against every tracked row for the key path, accept the documented legacy/unverified custody fingerprints, and fail before generating the replacement only when a verified row disagrees.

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
Lease acquisition, scope grouping, orphan sweep and namespace sharing, promote/restore rename rollbacks, recovery forward/backward decisions, `key_id` validation, and the authorize/deauthorize/probe awk scripts all read as sound. The lint ratchet script was NOT run (shell approval was denied), so the primary should run it. A shared-account finding was dropped: the account label derives from the key basename (`shared` for `sprite_ed25519`), so no path producing mixed labels for one key file was proven. Provider selection in `provider_config` (1217-1232) may be ambiguous when a shared label matches several configured accounts; that deserves a separate look.
