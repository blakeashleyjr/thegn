Verdict: done

## Fixed

- `crates/thegn-core/src/proxy/classify.rs`: structured error objects matched availability keywords as raw substrings, so a request-specific 400/2xx error whose message or field named `credit_card_number` or `quota_limit` cooled the lane down as `Exhausted`. Keywords now require identifier boundaries (with plural `s` allowed) and structured errors also consider the clear availability signals. Test: `structured_field_mentions_are_soft_but_availability_signals_exhaust`.
- `crates/thegn-core/src/proxy/cost.rs`: `versioned_receipt` priced an empty tariff with absent usage counters as `estimate_micro_usd: Some(0)` / `PriceBookEstimate`, displaying unknown usage as free. A tariff with no rates now keeps estimate/local unknown. Test: `empty_tariff_does_not_price_unknown_usage_as_free`.
- `crates/thegn-core/src/provision_journal.rs`: `read_initial_result` used the creating helper `open_initial_dir`, so reading the default initial-attempt record created `~/.local/state/thegn/provider/initial` and `chmod`ded an existing directory to `0700`. It now opens an existing private directory like `read_initial_in`, returning `None` when absent. Test: `reading_default_initial_result_does_not_create_state_directories`.
- `crates/thegn-core/src/proxy/creds.rs`: `split_keys` documented splitting on whitespace but only split on space, `\t`, `\n`, `\r`; vertical tab, form feed, and Unicode whitespace stayed inside keys. It now splits on `char::is_whitespace` plus `,`/`;`. Test: `split_keys_splits_on_all_whitespace`.
- `docs/help/environments.md`: the lowercase `env.<name>.provider.id` rule omitted Vercel even though `validate_config` rejects uppercase Vercel ids; the list now includes Vercel.

## Files

- `crates/thegn-core/src/proxy/classify.rs`: boundary-aware availability keyword matcher and structured-error signals; new regression test.
- `crates/thegn-core/src/proxy/cost.rs`: empty-tariff missing-rate guard; new regression test.
- `crates/thegn-core/src/provision_journal.rs`: non-creating default initial-result lookup; new regression test.
- `crates/thegn-core/src/proxy/creds.rs`: full-whitespace key splitting; new regression test.
- `docs/help/environments.md`: Vercel added to lowercase provider-id documentation.

## Tests added

- `structured_field_mentions_are_soft_but_availability_signals_exhaust`: proves structured field names with `credit`/`quota` substrings are Soft while real quota/rate-limit signals remain Exhausted.
- `empty_tariff_does_not_price_unknown_usage_as_free`: proves a no-rate tariff yields no numeric estimate/local billed amount and `Unknown` source rather than zero estimate.
- `reading_default_initial_result_does_not_create_state_directories`: proves reading a missing default initial attempt leaves the state directory uncreated.
- `split_keys_splits_on_all_whitespace`: proves vertical tab, form feed, and NBSP separate keys.

## Uncertainty

- `crates/thegn-core/src/proxy/cost.rs` (`empty_tariff_does_not_price_unknown_usage_as_free`): `TariffRevision::new(0, "no-rates", [])` relies on type inference for the empty array against `IntoIterator<Item = (TariffCategory, IntegerRate)>`; I believe this infers, but did not compile-check it.
- `crates/thegn-core/src/provision_journal.rs` (new test): uses `EnvGuard::set` with both `XDG_STATE_HOME` and `LOCALAPPDATA`; matches existing test patterns but not compiled here.
- `crates/thegn-core/src/proxy/classify.rs` (matcher): plural-`s` boundary handling was reasoned against existing tests; not executed.

## Findings

- **Corrupt-journal cancel reads an unbounded file into memory — medium — `crates/thegn-core/src/provision_journal.rs:408`**
  `load_private` bounds `<id>.json` reads to `MAX_JOURNAL_BYTES + 1`, but when it returns `Stored::Unreadable`, `cancel_private_with` reopens the file and calls `read_to_end` with no limit before writing `<id>.json.corrupt`. A corrupt/oversized journal (for example a 1 GiB `<id>.json` under `$XDG_STATE_HOME/thegn/provider/deferred/`) makes cancel allocate the whole file and duplicate it on disk, risking OOM/disk exhaustion.
  Suggested fix: stream the corrupt file into the atomic `.corrupt` replacement with a bounded chunk loop (or cap the preserved bytes and record truncation), so cancel never buffers an unbounded journal.

- **JSONL analytics row is not deserializable despite the reader contract — medium — `crates/thegn-core/src/proxy/export.rs:25`**
  `openspec/changes/qualify-analytics-jsonl/design.md` says "JSONL readers can parse each line as one `AnalyticsRowV1`", and the spec scenario says a serialized row can be parsed back with its fields available, but `AnalyticsRowV1` (and `ReceiptStatus`) derive only `Serialize`. A Rust reader cannot deserialize a line into `AnalyticsRowV1`; the existing test only parses into `serde_json::Value`.
  Suggested fix: derive `Deserialize` for `ReceiptStatus` and implement `Deserialize` for `AnalyticsRowV1` (e.g. via a helper with `record_type: String`, validating it equals `"model_proxy.usage"` and keeping the public field static).

- **Auth exhaustion from response bodies loses its auth classification — low — `crates/thegn-core/src/proxy/classify.rs:130`**
  `classify_response` maps any non-401/403 availability body (for example `classify_response(400, br#"{"error":{"message":"invalid api key"}}"#)`) to `(Exhausted, "HTTP 400 (upstream availability error)")`. Passing that reason to `is_auth_exhaustion_reason` returns false because the auth signal was collapsed into the generic text, even though the function documents auth/credential messages as auth-class.
  Suggested fix: when the matched availability keyword is an auth signal (`invalid api key`, `unauthorized`, `forbidden`), return a value-free `"HTTP {status_code} (auth)"` reason so `is_auth_exhaustion_reason` preserves the distinction without echoing the body.

## Checked

- Read all nine listed files, their callers in `thegn-host`/`thegn-proxy`, their unit tests, and the matching `docs/help`/`openspec` contracts; other paths (attribution HMAC/expiry, provider admission grammars/redaction, credential grants/env stripping, cost arithmetic/tariff revision immutability, journal lock ordering/atomic writes, export status/null-cost rules) read as sound.
- Ran the requested awk-extracted ratchet script; no `ERROR` line names any file changed here. The script still prints 716 baseline errors unrelated to this diff (mostly unexpanded `{{...}}` justfile template placeholders in the extraction, plus pre-existing tracked-ignore/ignored-result/db-open entries).
- Did not run cargo, just, nix, rustc, or tests, as instructed.
