Verdict: done

## Fixed

- `crates/thegn-core/src/placement.rs`: `[env.k8s] pod` is documented as a name or selector, and `kubectl exec pod/tg` works, but the lifecycle argv prefixed it again (`kubectl wait pod/pod/tg`, `port-forward pod/pod/tg`, `run pod/tg`, `delete pod pod/tg`), so `ensure()`, `teardown()` and `env forward` all failed for the `pod/<name>` spelling. Added a private `K8sPlacement::pod_name()` that strips a `pod/` or `pods/` prefix for those four argvs. Test: `placement::tests::k8s_lifecycle_argv_accepts_a_pod_resource_form`.
- `crates/thegn-core/src/pipeline_validate.rs`: an Elixir/Mix compile break (`== Compilation error in file …`, `** (CompileError)`, `** (SyntaxError)`, `** (TokenMissingError)`) matched no compile marker, and the `elixir` test markers include a bare `** (`, so it was classified `TestFailure` and an agent was sent to fix a test instead of the build. Added those four Elixir-specific strings to `COMPILE_MARKERS`. Test: `pipeline_validate::tests::an_elixir_compile_break_is_a_compile_error_not_a_test_failure`.
- `crates/thegn-core/src/pipeline_validate.rs`: `classify` trims the matcher before choosing its rules, but the rspec special case in `digest` matched it untrimmed. A matcher of ` rspec ` classified as `TestFailure`, then digested with markers that can never match one line (they contain `\n`), so the digest fell back to the tail and dropped the failed examples. The digest now trims the matcher too. Test: `pipeline_validate::tests::an_rspec_digest_trims_the_matcher_like_classify_does`.

## Findings

### K8s `pod` label selectors are documented but not supported
- Severity: low
- Where: `crates/thegn-core/src/placement.rs:533` (`K8sPlacement::pod` doc) and `crates/thegn-core/src/config_env_tables.rs:230`
- What goes wrong: the docs say `pod` can be a "selector" (the placement doc gives `name=…` as an example). Setting `pod = "app=dev"` builds `kubectl exec -it app=dev -- …`, `kubectl wait pod/app=dev` and `kubectl delete pod app=dev`. kubectl does not accept a label selector as a positional pod name, so every exec and lifecycle call fails with "not found".
- Suggested fix: either change the docs to say "pod name (or `pod/<name>`)", or resolve a `k=v` selector to a pod name first (`kubectl get pods -l … -o name`) before building the argv.

### `file_transfer_host` leaves a scoped IPv6 literal unbracketed
- Severity: low
- Where: `crates/thegn-core/src/placement.rs:298` (`SshPlacement::file_transfer_host`)
- What goes wrong: `"fe80::1%eth0".parse::<Ipv6Addr>()` fails because of the zone id, so the host comes back unbracketed. The `host:path` operand then reads as `fe80::1%eth0:/srv/work`, which scp, rsync and sshfs split at the first colon. This affects `deliver.rs:959` and `projection/mod.rs:566`.
- Suggested fix: before parsing, strip a `%zone` suffix and test the remainder as an IPv6 address. If it parses, bracket the whole original host (`[fe80::1%eth0]`).

## Checked

Read all of `pipeline_validate.rs` (classification order, timeout handling, environment-denial tier, lint tiers, digest redaction, truncation and de-duplication), all of `pipeline_verdict.rs` (size, count and field bounds, schema/commit/declared checks, credential rejection, severity floor and verdict rank logic; it has no callers yet, so all of it is latent), and `placement.rs` (dtach session id, remote launch and mosh fallback scripts, probe classification, ssh/k8s/provider wrapping, preview forward argv, bounded lifecycle runner), plus the callers in `thegn-host/src/daemon/stage_executor.rs`, `thegn-svc/src/projection/mod.rs` and `envbuild.rs`. Apart from the items above, I found these sound.
