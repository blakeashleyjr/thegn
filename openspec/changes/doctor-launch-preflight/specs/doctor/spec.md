# Doctor launch preflight

## ADDED Requirements

### Requirement: Strict doctor checks launch preconditions

`thegn doctor --strict` SHALL exit nonzero only when a configured launch
precondition is false: no usable sandbox backend for the configured isolation,
the effective sandbox below its configured isolation floor, a reachable daemon
with a version different from the client, a live daemon whose version cannot be
verified, a configured SSH pane without a persistence path for its transport,
or a required resident bridge that is absent or unreadable.

Doctor SHALL collect live launch probes at the command boundary and render text,
JSON, and strict results from that collection. Bundle rendering SHALL not probe
independently configured SSH environments.

The report maps launch claims to output and strict applicability as follows:

| Claim                                                               | Output                                                                         | Strict applicability                                                                                                                                            |
| ------------------------------------------------------------------- | ------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Sandbox backend selection, effective isolation, and floor admission | `sandbox.selected_backend`, `sandbox.containment`, and the text `selected` row | Fail when no candidate is admitted or the admitted class misses a refusing floor.                                                                               |
| Daemon identity and version                                         | `identification.daemon` and `strict.daemon`                                    | A verified version mismatch or a live endpoint with unavailable identity fails; no endpoint and an unavailable endpoint identity are reported states.           |
| SSH pane persistence                                                | `ssh_persistence[]` and the text SSH persistence section                       | Fail when a reachable target has no persistence path for its effective transport after its SSH fallback. Unreachable probes are `unverified` and informational. |
| Resident bridge                                                     | `resident_bridge` and `strict.claims.resident_bridge`                          | Fail only when remote/provider launch configuration requires the bridge; otherwise availability is informational.                                               |
| Replay, update checks, and usage gauge                              | `replay`, `update_check`, and `usage_gauge`                                    | Informational. Gauge enablement and network consent are separate values.                                                                                        |

#### Scenario: Optional diagnostics do not fail strict mode

- **WHEN** replay or usage is off, an update is available, or an optional tool
  is absent
- **THEN** those conditions remain informational and do not fail strict mode

#### Scenario: SSH persistence follows pane transport

- **WHEN** an SSH pane's effective transport is mosh
- **THEN** persistence is satisfied by dtach or by both the local mosh client
  and remote mosh-server; an SSH fallback requires dtach

#### Scenario: A jump host requires dtach

- **WHEN** an SSH pane's resolved target has a `jump_host`, whatever transport
  is configured
- **THEN** its effective transport is ssh and persistence requires dtach, even
  when both mosh binaries are available

#### Scenario: Unverified probes are explicit

- **WHEN** a configured SSH or daemon endpoint cannot be verified
- **THEN** doctor reports an unverified state rather than presenting it as a
  verified successful claim

#### Scenario: Strict JSON describes failures

- **WHEN** `thegn doctor --strict --json` reports a failed precondition
- **THEN** its `strict` object has `ok: false` and a `violations` array whose
  entries contain `check`, `detail`, and `next_step`

#### Scenario: Strict text leads with actionable failures

- **WHEN** `thegn doctor --strict` reports a failed precondition
- **THEN** each failing check and its next step is printed before the other
  diagnostic sections

### Requirement: Doctor reports replay and usage configuration safely

Doctor JSON SHALL report whether replay is enabled and its configured byte and
duration caps. It SHALL report whether the usage gauge is enabled without
reading credentials when the gauge is off. It SHALL report network opt-in
separately from gauge enablement.

#### Scenario: Usage gauge is disabled

- **WHEN** doctor reports a disabled usage gauge
- **THEN** it reports the opt-in state from configuration and does not read
  provider credentials

#### Scenario: Usage gauge network consent is off by default

- **WHEN** the gauge is enabled and `usage.allow_network` is false
- **THEN** the report says the gauge is enabled and network requests are not
  opted in
