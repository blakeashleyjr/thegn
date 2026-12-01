# THE-150 audit remediation handoff

## Base check

- Worktree `tg/b334-the-150` was clean at start, based on `de99bc50a255567e6ad107e4ab1ea3df1a835b4d`; `origin/main` was `51f84e5d2a502e623eb67be2fef4f3d5c99a8629`.
- The base contains partial remediation already. Reverse-tunnel host admission already has a process-wide global semaphore (`GLOBAL_HOST_PERMITS`); the sandbox endpoint only enforced a per-run cap.
- Linear state could not be read from this environment. `delivery_state.py context THE-150` says THE-150 is outside the reviewed active inventory and directs checking Linear. Do not mark the parent or children Done based only on this source patch.
- The prescribed per-worktree state directory is read-only in this environment, so this handoff is stored with the OpenSpec change.

## Implemented slice

- Added a process-wide sandbox reverse-tunnel admission semaphore. Every accepted connection holds it for the lifetime of its socket and worker; overflow sockets close before a worker is spawned.
- Added `sandbox_global_cap_is_shared_across_tunnel_runs`, which proves cross-run rejection and permit release/recovery.
- OpenSpec delta: this change directory.
- Source review: formatted with rustfmt; `git diff --check` passes.

## Verification

- Mac bridge attempt: `cargo fmt --check -p thegn-svc` did not start; SSH could not resolve `ws-mac-1` (`macrun: could not ship base de99bc50...`).
- Required pending gates: `cargo clippy -p thegn-svc --all-targets -- -D warnings` and `cargo nextest run -p thegn-svc sandbox_global_cap_is_shared_across_tunnel_runs`, both through `macrun.sh`.
- Local compilation/testing was not run, per worktree instruction.

## Remaining audit follow-ups from supplied DAG

- Containment/remote: THE-100 -> THE-153; THE-155, THE-156, THE-177, THE-178; THE-181 must confirm whether its final acceptance requires a unified host/sandbox cap or explicit OS descriptor budgeting, then record issue acceptance.
- Model proxy: THE-159 -> THE-160; THE-183 -> THE-173; THE-151/THE-160/THE-173/THE-183 -> THE-180; THE-123; release gates THE-157/THE-182 -> THE-174.
- Plugin runtime: THE-154 -> THE-161/THE-165 -> THE-167/THE-166/THE-163/THE-170/THE-191 -> THE-162/THE-164/THE-169/THE-158; reconcile THE-108, THE-107 -> THE-168.
- Observe: THE-184 -> THE-188/THE-185; THE-188/THE-187/THE-185 -> THE-186; then THE-129.
- Control/API: THE-190 -> THE-195; THE-172 and unified ledger -> THE-201/THE-204/THE-203/THE-202 -> THE-192; reconcile THE-98.
- Release/CI: THE-157 -> THE-197; THE-157/THE-182/THE-174 -> THE-52.
- Other independent roots: THE-152, THE-171, THE-175, THE-176, THE-179, THE-189, THE-193. Latest supplied edge THE-244 blocks THE-152.
- The full 413-child list and current statuses remain authoritative in Linear; verify every child disposition, dependency edge, existing-owner link, aggregate gate, queue acceptance, and generated/docs/OpenSpec/ledger agreement there.
