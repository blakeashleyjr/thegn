# MAC-LEAD gate fixes

## Clippy errors

- `crates/thegn-host/src/cmd/doctor_lead.rs`: `mac_sandbox_doctor_output_names_seatbelt` used `Option::is_some_and` on `check.fix`, moving the field before `check` was inserted into `LeadReadiness`. Changed the assertion to call `as_ref().is_some_and(...)`, preserving the check for later use.
- `crates/thegn-host/src/lead/launch.rs`: `no_revoke_mcp` is a test fixture hook and has no production callers, so the non-test build reported dead code under `-D warnings`. Gated the helper with `#[cfg(test)]`; test uses remain available.

## Failing tests

The supplied gate output listed no failing test names or panic messages.

## Verification and open questions

- `git diff --check` passed.
- Did not run Cargo, Just, Nix, rustc, builds, or tests, as required for this lane.
- No remaining uncertainty identified from the supplied gate output.
