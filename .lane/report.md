# THE-2908 build gate report

## Clippy

No Clippy errors were reported by the central gate.

## Failing test

- `thegn-svc::vercel_job::vercel_upload_failure_rolls_back_sandbox`: The test counted every `POST` whose path ended in `/cmd` and expected zero. Reading `VercelProvider::write_mode` in `crates/thegn-svc/src/vercel/files.rs` shows that a failed upload runs a synchronous `mkdir -p` command before retrying the upload. The fixture therefore records three `wait: true` `/cmd` calls while provisioning; those are not dispatches of the recipe. Updated the assertion to check that no `/cmd` request with `wait: false` (the detached recipe dispatch) occurred. The rollback, upload-failure and rejected-attempt assertions remain intact.

## Verification and open questions

- Did not run Cargo, Just, Nix, rustc, builds, or tests, as requested.
- No unresolved questions from the gate output.
