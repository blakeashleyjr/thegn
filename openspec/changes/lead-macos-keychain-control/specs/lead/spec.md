# Lead macOS keychain control

## ADDED Requirements

### Requirement: Lead login keychain access is configurable

The Lead configuration SHALL allow the login keychain by default. On macOS setup SHALL ask for the choice before showing the config write preview, default to allowing access, and persist the selected value as `[lead] macos_keychain`. A resumed setup without a recorded choice SHALL ask again, even when the agent and daemon are already configured. Other platforms SHALL skip the choice and SHALL NOT write a keychain value solely because setup ran there. The doctor SHALL report whether keychain access is allowed or denied.

#### Scenario: Default access

- **WHEN** the Lead launches on macOS with `[lead] macos_keychain` unset or true
- **THEN** the Seatbelt profile allows the login keychain and contains no keychain-specific deny rules

#### Scenario: Opt out

- **WHEN** the user chooses to deny keychain access during setup
- **THEN** the config preview shows `macos_keychain = false` before confirmation and setup persists false before enabling the Lead

#### Scenario: Keychain directory aliases a grant

- **WHEN** a writable grant resolves to the canonical directory of the user's Keychains path and keychain access is disabled
- **THEN** the Seatbelt profile denies reads and writes for both the lexical and canonical directory after all path grants

#### Scenario: Doctor reports the setting

- **WHEN** `thegn doctor` inspects a configured Lead on macOS
- **THEN** its report says whether login keychain access is allowed or denied
