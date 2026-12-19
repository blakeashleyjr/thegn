# Tasks

One task maps to each WS11 P1 and P2 implementation item. Tick each item when that implementation milestone
is complete; strict OpenSpec validation is an acceptance gate for this contract lane.

## P1: preset contract and launch foundations

- [ ] WS11-P1-02: Define the preset schema, parser, validator, and state / executable-config split.
- [ ] WS11-P1-03: Resolve preset tokens and admit safe paths for the launch's real HOME.
- [ ] WS11-P1-04: Implement shipped, user-file, and inline preset layering and replacement semantics.
- [ ] WS11-P1-05: Ship Codex and Claude presets with the required host checks.
- [ ] WS11-P1-06a: Ship the Gemini, OpenCode, and Pi presets.
- [ ] WS11-P1-06b: Ship the Cursor and Copilot presets.
- [ ] WS11-P1-06c: Ship the Amp, Aider, and Goose presets as unverified.
- [ ] WS11-P1-07: Add preset config keys, repository clamps, and preset matching.
- [ ] WS11-P1-08: Add the preset CLI, catalog, doctor section, and help page.

## P2: preset launch behavior and evidence

- [ ] WS11-P2-01: Add the manifest, truth, and host-facts adapter for launch planning.
- [ ] WS11-P2-02: Implement the shared `plan_agent_launch` nesting engine.
- [ ] WS11-P2-03: Wire preset launch planning and adjustments into every launch path.
- [ ] WS11-P2-04: Inject preset argv after the matched program when required.
- [ ] WS11-P2-05: Implement credential modes, sealed credential rules, and key migration.
- [ ] WS11-P2-06: Migrate hard-coded agent facts to presets, including login sync.
- [ ] WS11-P2-07: Add the preset verification matrix runner.
- [ ] WS11-P2-08: Lower agent homes into state and executable-config grants.

## Validation

- [ ] Run `openspec validate --all --strict`; this is an acceptance gate for the contract lane.
