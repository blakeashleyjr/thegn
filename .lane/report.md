Verdict: implementation-ready

Fix pass, docs only (OpenSpec `add-smolvm-backend`):
- `specs/sandbox/spec.md`: requirement text and positive scenario now require a same-instance cross-pane check (write in one pane, read from later enters of the running instance, and after stop/start). Added a negative scenario for a writable overlay discarded only after the next pane could observe it; the control stays unsupported and sealed refuses, as it does when the check is unverified.
- `tasks.md`: the manual verification task (1.3) now specifies the cross-pane check.
- `proposal.md`, `design.md`: summaries say three requirements and cite O23.

Tests: none (spec text). Nothing compiled or run; the lint ratchets and strict `openspec validate` were not run in this pass.
