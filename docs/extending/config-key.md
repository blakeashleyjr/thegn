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
3. **Environment:** new config keys are settable as `THEGN__SECTION__KEY`
   through `crates/thegn-core/src/env_contract.rs`, including keys a CI job
   needs to change. If a key decides trust, isolation or spending, or holds
   credentials, add it to `GENERIC_DENY` there with the reason. If the default
   config leaves it unset, add it to `UNSET_BY_DEFAULT` there. Do not add a
   line to `Config::env_overlay`: its hand-written names are frozen
   compatibility overrides. Keep those overrides registered and exercised.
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
`env_overlay_coverage` (a key is neither settable through the generic layer nor
denied with a reason; frozen compatibility overrides must stay registered and
exercised), `hm_module_drift` (nix renders a key the schema lacks, or offers an
enum value the binary rejects), `marked_definition_count_is_pinned` (a new
`config_enum!` bumps the pin deliberately), `config validate --strict`
(reserved / unknown keys).
