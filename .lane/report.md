Verdict: done

## Fixed

- `crates/thegn-core/src/proxy/classify.rs`: structured error objects matched availability keywords as raw substrings, so a request-specific 400/2xx error whose message or field named `credit_card_number` or `quota_limit` cooled the lane down as `Exhausted`. Keywords now require identifier boundaries (with plural `s` allowed), while known structured error `code`/`type` values (`billing_error`, `rate_limit_error`, `quota_exceeded`, auth/quota/model/transport codes) are matched explicitly so a generic message cannot hide a real availability signal. Test: `structured_field_mentions_are_soft_but_availability_signals_exhaust`.
- `crates/thegn-core/src/proxy/cost.rs`: `versioned_receipt` priced an empty tariff with absent usage counters as `estimate_micro_usd: Some(0)` / `PriceBookEstimate`, displaying unknown usage as free. An empty tariff now treats an unreported counter as missing evidence, so `ProviderUsage::default()` stays unknown while explicitly reported zero counters still price to `Some(0)`. Tests: `empty_tariff_does_not_price_unknown_usage_as_free` and `empty_tariff_prices_explicit_zero_usage_as_zero`.
- `crates/thegn-core/src/provision_journal.rs` and `crates/thegn-core/src/fsperm.rs`: `read_initial_result` used the creating helper `open_initial_dir`, so reading the default initial-attempt record created `~/.local/state/thegn/provider/initial` and `chmod`ded an existing directory to `0700`. It now walks `provider/initial` from the state anchor with `fsperm::open_existing_dir_beneath` without creating components or following symlinks, then enforces owner-only permissions on the held leaf via `PrivateDir::restrict_to_owner` (whose non-Unix path now applies the owner-only DACL instead of returning `Unsupported`). Tests: `reading_default_initial_result_does_not_create_state_directories`, `reading_default_initial_result_rejects_symlinked_provider_component`, `reading_default_initial_result_rejects_dangling_provider_symlink`.
- `crates/thegn-core/src/proxy/creds.rs`: `split_keys` documented splitting on whitespace but only split on space, `\t`, `\n`, `\r`; vertical tab, form feed, and Unicode whitespace stayed inside keys. It now splits on `char::is_whitespace` plus `,`/`;`. Test: `split_keys_splits_on_all_whitespace`.
- `docs/help/environments.md`: the lowercase `env.<name>.provider.id` rule omitted Vercel even though `validate_config` rejects uppercase Vercel ids; the list now includes Vercel.

## Files

- `crates/thegn-core/src/proxy/classify.rs`: boundary-aware availability keyword matcher, explicit structured availability `code`/`type` recognition, and extended regression cases.
- `crates/thegn-core/src/proxy/cost.rs`: empty-tariff missing-evidence guard that preserves explicit zero usage; complementary regression test.
- `crates/thegn-core/src/provision_journal.rs`: anchored, non-creating default initial-result lookup with symlink and no-creation regressions using `IsolatedState`.
- `crates/thegn-core/src/fsperm.rs`: non-Unix `PrivateDir::restrict_to_owner` now applies the owner-only directory restriction.
- `crates/thegn-core/src/proxy/creds.rs`: full-whitespace key splitting; new regression test.
- `docs/help/environments.md`: Vercel added to lowercase provider-id documentation.

## Tests added

- `structured_field_mentions_are_soft_but_availability_signals_exhaust`: proves structured field names with `credit`/`quota` substrings are Soft while real quota/rate-limit and `billing_error`/`rate_limit_error`/`quota_exceeded` code-or-type signals remain Exhausted.
- `empty_tariff_does_not_price_unknown_usage_as_free`: proves a no-rate tariff with absent usage yields no numeric estimate/local billed amount and `Unknown` source rather than zero estimate.
- `empty_tariff_prices_explicit_zero_usage_as_zero`: proves a no-rate tariff with every billable counter explicitly zero yields `Some(0)` estimate/local amount and `PriceBookEstimate`.
- `reading_default_initial_result_does_not_create_state_directories`: proves reading a missing default initial attempt leaves the isolated state directory uncreated.
- `reading_default_initial_result_rejects_symlinked_provider_component`: proves a `provider` symlink to an outside directory containing an owner-only `initial` journal is rejected with `InvalidInput` rather than replaying that journal.
- `reading_default_initial_result_rejects_dangling_provider_symlink`: proves a dangling `provider` symlink is rejected rather than reported as an absent attempt.
- `split_keys_splits_on_all_whitespace`: proves vertical tab, form feed, and NBSP separate keys.

## Uncertainty

- `crates/thegn-core/src/fsperm.rs` (`PrivateDir::restrict_to_owner`): the non-Unix branch now calls the existing `restrict_dir_to_owner(&self.path)`; that branch was inspected but not compiled on a non-Unix host.
- `crates/thegn-core/src/provision_journal.rs` (symlink regressions): both assert `error.kind() == InvalidInput`, expecting the anchored walk to map `ELOOP`/`ENOTDIR` or the Windows symlink metadata check to `InvalidInput`; not executed here.
- `crates/thegn-core/src/proxy/classify.rs` (`structured_availability_error`): uses `serde_json::Value::as_object` and `Map::get(*field)` over a `&&str` iterator item, matching existing repo patterns; not compiled here.
- `crates/thegn-core/src/proxy/cost.rs` (`empty_tariff_prices_explicit_zero_usage_as_zero`): `TariffRevision::new(0, "no-rates", [])` relies on type inference for the empty array against `IntoIterator<Item = (TariffCategory, IntegerRate)>`; I believe this infers, but did not compile-check it.

## Findings

- **Corrupt-journal cancel reads an unbounded file into memory — medium — `crates/thegn-core/src/provision_journal.rs:418`**
  `load_private` bounds `<id>.json` reads to `MAX_JOURNAL_BYTES + 1`, but when it returns `Stored::Unreadable`, `cancel_private_with` reopens the file and calls `read_to_end` with no limit before writing `<id>.json.corrupt`. A corrupt/oversized journal (for example a 1 GiB `<id>.json` under `$XDG_STATE_HOME/thegn/provider/deferred/`) makes cancel allocate the whole file and duplicate it on disk, risking OOM/disk exhaustion.
  Suggested fix: stream the corrupt file into the atomic `.corrupt` replacement with a bounded chunk loop (or cap the preserved bytes and record truncation), so cancel never buffers an unbounded journal.

- **JSONL analytics row is not deserializable despite the reader contract — medium — `crates/thegn-core/src/proxy/export.rs:25`**
  `openspec/changes/qualify-analytics-jsonl/design.md` says "JSONL readers can parse each line as one `AnalyticsRowV1`", and the spec scenario says a serialized row can be parsed back with its fields available, but `AnalyticsRowV1` (and `ReceiptStatus`) derive only `Serialize`. A Rust reader cannot deserialize a line into `AnalyticsRowV1`; the existing test only parses into `serde_json::Value`.
  Suggested fix: derive `Deserialize` for `ReceiptStatus` and implement `Deserialize` for `AnalyticsRowV1` (e.g. via a helper with `record_type: String`, validating it equals `"model_proxy.usage"` and keeping the public field static).

- **Auth exhaustion from response bodies loses its auth classification — low — `crates/thegn-core/src/proxy/classify.rs:170`**
  `classify_response` maps any non-401/403 availability body (for example `classify_response(400, br#"{"error":{"message":"invalid api key"}}"#)`) to `(Exhausted, "HTTP 400 (upstream availability error)")`. Passing that reason to `is_auth_exhaustion_reason` returns false because the auth signal was collapsed into the generic text, even though the function documents auth/credential messages as auth-class. The live health path at `thegn-proxy/src/health.rs:81` calls `backoff::classify_exhaustion`, which also does not recognize a bare `(auth)` suffix on HTTP 400, so it would classify the reason as `ClientError` rather than `Auth`.
  Suggested fix: when the matched keyword is an auth signal (`invalid api key`, `unauthorized`, `forbidden`), return a fixed value-free reason recognized by both consumers (for example `"HTTP {status_code} unauthorized (auth)"`), or return `"HTTP {status_code} (auth)"` and teach `backoff::classify_exhaustion` to recognize that suffix, so auth backoff is preserved without echoing upstream body text.

## Checked

- Read all nine listed files, their callers in `thegn-host`/`thegn-proxy`, their unit tests, and the matching `docs/help`/`openspec` contracts; other paths (attribution HMAC/expiry, provider admission grammars/redaction, credential grants/env stripping, cost arithmetic/tariff revision immutability, journal lock ordering/atomic writes, export status/null-cost rules) read as sound.
- Ran the requested awk-extracted ratchet script; no `ERROR` line names any file changed here. The script still prints 716 baseline errors unrelated to this diff (mostly unexpanded `{{...}}` justfile template placeholders in the extraction, plus pre-existing tracked-ignore/ignored-result/db-open entries). The state-env ratchet is also clean for `provision_journal.rs` now that the test uses `IsolatedState`.
- Did not run cargo, just, nix, rustc, or tests, as instructed.
