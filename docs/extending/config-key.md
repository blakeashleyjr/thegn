# Add a config key

1. **Declare it** on the owning struct in `crates/thegn-core/src/config*.rs`
   with a doc comment (it becomes the schema description) and a `Default`.
   Enumerated values use `config_enum!` — never a bare `String` with a
   documented vocabulary — and a value that is accepted but not implemented
   is marked `reserved`.
2. **Document it** in the fragment under `config/example/`
   (`NNN-<section>.toml`) that holds its `[section]`, as
   `# key = default  # what it does`, then run `just config-example` to
   regenerate `config/config.toml.example` and commit both. The
   config-reference help page is generated from that file at runtime.
3. **Env knob (optional but preferred for anything a CI job would flip):**
   one line in `Config::env_overlay` (`crates/thegn-core/src/config.rs`),
   named `THEGN_<SECTION>_<KEY>`, and a pair in the
   `env_overlay_covers_every_knob` test. Otherwise pin the key in
   `test/env-overlay-ratchet.txt` with a reason.
4. **home-manager:** expose stable user-owned keys in `nix/hm-module.nix`, or
   add a reasoned omission to the tested `OMITTED` ledger in
   `crates/thegn-core/tests/hm_module_drift.rs`. Secret-bearing values need
   secret references with activation-time materialization; executable-bearing
   values need a documented omission rationale.
5. **Schema:** regenerate the published `docs/api/config-v1.json` with
   `THEGN_UPDATE_SNAPSHOTS=1 cargo test -p thegn-core --test config_schema`.
6. **Tests** for any logic (thegn-core is 95%-line gated).

**Gates:** `gen_config_example.py --check` (example out of step with its
fragments), `config_example` (undocumented key), `config_schema` (stale
published schema), `just config-schema-lint` (example rejected by it),
`env_overlay_coverage`
(no knob and not pinned; knob not exercised), `hm_module_drift` (nix renders
a key the schema lacks, or offers an enum value the binary rejects),
`marked_definition_count_is_pinned` (a new `config_enum!` bumps the pin
deliberately), `config validate --strict` (reserved / unknown keys).
