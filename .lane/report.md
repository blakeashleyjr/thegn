# THE-2370 central gate follow-up

## Gate findings

- **Clippy:** no errors were reported.
- **Workspace nextest:** no failing tests were reported.
- **`just test-dev-live`:** the recipe reported two errors, but the supplied
  gate excerpt contains only one traceback. The visible error is in
  `test_main_builds_once_then_rebuilds_after_input_edit` in
  `test/dev_live_test.py`: the test patches `live.__file__` to a temporary
  checkout and calls `live.main`, while `scripts/dev_live.py::instance_layout_path`
  reads `instance-layout.txt` relative to that patched path. The temporary
  checkout fixture does not create that file, so `dev_paths` raises
  `FileNotFoundError`.
- These paths are unchanged by the THE-2370 lane commits; the lane diff changes
  inbox/autopilot documentation and OpenSpec text only. The layout lookup was
  introduced in `f239a49c07` (`scripts/dev_live.py`), outside this lane. Per the
  task instruction to leave unrelated failures alone, I made no change to the
  launcher or its test. The second reported error cannot be diagnosed from the
  supplied excerpt because its traceback is absent.

## Work and verification

- No lane-caused build-gate issue was identified to fix.
- Per instruction, no `cargo`, `just`, `nix`, `rustc`, build, or test command was
  run here. The central gate result remains unresolved for the unrelated
  `test-dev-live` recipe failure.
- Lane source paths reviewed: `docs/help/inbox.md`,
  `extensions/skills/lead/SKILL.md`,
  `openspec/changes/add-native-inbox/proposal.md`,
  `openspec/changes/add-native-inbox/specs/inbox/spec.md`,
  `openspec/changes/fold-autopilot-into-rules/proposal.md`, and
  `delivery/index.json`.
