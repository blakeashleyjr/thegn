Verdict: implementation-ready

The decision (option 1) was already specified in openspec/changes/add-remote-daemon (spec, design, tasks 1.1/1.2). No code change is needed, and no `remote_daemon` config key exists in code yet.

Changed: openspec/changes/add-remote-daemon/design.md, one sentence recording E11 and that `auto` can be added later.

Tests: none (doc only). Compile risk: none.

Not done: install code, config key, aarch64 artifact build. Those belong to the W4 issues (P5-01 onward).
