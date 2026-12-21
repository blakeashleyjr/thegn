# Lead macOS keychain control

Linear: THE-3090.

## Why

The Lead agent needs login keychain access for agent sign-in, while some users need to disable that access. The setting must remain effective through the Seatbelt path policy and visible in setup and doctor.

## What Changes

macOS Lead setup records an allow-by-default keychain choice before previewing the config write. When disabled, Seatbelt denies keychain services and the Keychains directory after path grants, including canonical aliases. `thegn doctor` reports the active setting.

## Impact

Code: `config_lead.rs`, `lead/setup.rs`, `lead/launch.rs`, `lead_sandbox.rs`, `cmd/doctor_lead.rs`.
