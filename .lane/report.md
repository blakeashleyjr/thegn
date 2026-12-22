Verdict: implementation-ready

## Fixed

- `crates/thegn-core/src/placement.rs`, `crates/thegn-core/src/config_env_tables.rs`, `crates/thegn-core/src/config_validate.rs`: with `pod = "pod/--all"` or `"pods/--all"` the old `pod_name()` stripped the resource prefix and passed `--all` as a separate operand, so `env down` ran `kubectl delete pod --all` and image bring-up passed the bare flag to `kubectl run`. Deletion, wait, and port-forward now keep a single normalized `pod/<name>` resource operand; exec keeps a leading-dash value in resource form; `ensure_argv()` refuses an invalid bare name and `ensure()` returns an error before spawning; config admission rejects invalid pod names while accepting bare, `pod/<name>`, and `pods/<name>` forms. Tests: `placement::tests::k8s_flag_like_pod_names_cannot_inject_lifecycle_options` proves both prefixed flag-like spellings produce no `--all` operand, no `kubectl run` argv, and an error from `ensure()`; `placement::tests::k8s_lifecycle_argv_accepts_a_pod_resource_form` keeps valid `pod/tg`/`pods/tg` lifecycle and forwarding coverage plus bare-name deletion; `config_validate::tests::k8s_pod_names_are_strict_checked` covers accepted and rejected config values.
- `crates/thegn-core/src/pipeline_validate.rs`: indented `** (CompileError)`, `** (SyntaxError)`, and `** (TokenMissingError)` lines inside an ExUnit failure block matched the global compile markers and were classified `CompileError` instead of `TestFailure`. Those Elixir compiler exception markers are now matched only at column zero, while the `== Compilation error in file` banner stays a global compile marker with precedence; `digest()` selects compile-evidence lines with the same top-level rule so an indented ExUnit exception does not enter a build digest. Tests: `pipeline_validate::tests::indented_exunit_exceptions_stay_test_failures` covers all three indented exceptions as `TestFailure` with matching digests and a mixed banner case as `CompileError`; `pipeline_validate::tests::an_elixir_compile_break_is_a_compile_error_not_a_test_failure` retains the genuine build-error fixtures and now also checks their digests.
- `openspec/specs/placement/spec.md` and `openspec/specs/agent-orchestration/spec.md`: added placement scenarios for equivalent pod name/resource forms across lifecycle/forwarding and flag-like pod safety, plus validation scenarios for Mix build breaks versus ExUnit failures and padded RSpec matcher evidence; the existing RSpec digest fix itself is unchanged.

## Findings

### `file_transfer_host` leaves a scoped IPv6 literal unbracketed
- Severity: low
- Where: `crates/thegn-core/src/placement.rs:298` (`SshPlacement::file_transfer_host`)
- What goes wrong: `"fe80::1%eth0".parse::<Ipv6Addr>()` fails because of the zone id, so the host comes back unbracketed. The `host:path` operand then reads as `fe80::1%eth0:/srv/work`, which scp, rsync and sshfs split at the first colon. This affects `deliver.rs:959` and `projection/mod.rs:566`.
- Suggested fix: before parsing, strip a `%zone` suffix and test the remainder as an IPv6 address. If it parses, bracket the whole original host (`[fe80::1%eth0]`).

## Checked

Read all of `pipeline_validate.rs`, `pipeline_verdict.rs` (latent, no callers yet), `placement.rs`, the k8s config path in `config_env_tables.rs`, `config_validate.rs` and `envbuild.rs`, and the caller paths in `thegn-host/src/cmd/env.rs`, `env_ui.rs`, `palette.rs` and `sandbox_tests.rs`. Verified that no other caller depends on the old unvalidated `pod_name()` behavior or on a bare pod name being passed to `kubectl run`. The selector documentation was corrected to list only pod names and `pod/`/`pods/` resource forms.

## Verification notes

- This fix pass ran no `cargo`, `just`, `nix`, `rustc`, or test command, per the lane instruction; the integration gate is responsible for compiling and running the tests. The earlier commit `39bdac4247` recorded `cargo clippy`, `cargo test` and `cargo fmt` results plus 714 existing ratchet errors; those are prior author-reported claims, not re-verified here.
- The prescribed ratchet sweep was run read-only and printed 715 pre-existing `ERROR` lines, dominated by stale shrink-only allowlist entries in other crates; none points at the source edits in this pass. It also flags `.lane/commit-msg.txt` and `.lane/report.md` under the tracked-ignore guard because the earlier commit tracked those ignored files.
- Unsure compile/correctness points: none identified by source inspection; the Elixir top-level marker rule assumes Mix prints its raised exception at column zero, as the existing genuine fixtures do, while ExUnit indents failure-block exceptions.
