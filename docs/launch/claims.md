# Launch claims ledger

This ledger maps the retained wording in `README.md` and `docs/launch/` to
named Rust tests or a published measurement. The two issue-named inputs,
`launch-story.draft.md` and `README.launch-draft.md`, are absent from this
checkout and have no tracked history at the reviewed lane tip. Their intended
replacement surfaces or withdrawal have not been confirmed by the issue owner;
that disposition remains open, so this ledger does not claim to audit their
unavailable text.

Test references include the repository-relative source path and function name.
The drift check parses Rust declarations, resolves the exact path and function,
and checks each table row, including indented rows. The bwrap end-to-end test
requires an installed `bwrap` and usable unprivileged user namespaces; it skips
when either runtime prerequisite is unavailable.

| ID | Claim or wording | Evidence / disposition | Status |
| --- | --- | --- | --- |
| `LC-01` | README daemon copy (`README.md:510`) says a client can exit and the session remains available for reattachment. | test:`crates/thegn-host/tests/session_survives_sigkill_process.rs#sigkilled_client_leaves_session_pid_and_screen_intact_for_relaunch` | evidence-backed |
| `LC-02` | README default sandbox copy (`README.md:31`) says worktree panes use the standard profile by default. | test:`crates/thegn-core/src/config_tests.rs#sandbox_profile_defaults_and_env_overlay` | evidence-backed |
| `LC-03` | README sealed-profile copy (`README.md:35`) and launch-day sandbox answer (`docs/launch/launch-day.md:202`) describe sealed home protection; scope the claim to bwrap behavior. | test:`crates/thegn-core/tests/sandbox_sealed_home.rs#real_bwrap_sealed_cannot_read_canaries_but_worktree_and_git_work` | evidence-backed |
| `LC-04` | README sealed-home copy (`README.md:35`) limits the allowlist to reviewed files. | test:`crates/thegn-core/tests/sandbox_sealed_home.rs#allowlist_binds_files_only_and_new_credential_names_are_denied` | evidence-backed |
| `LC-05` | README runtime copy (`README.md:510-514`) reports cold and warm launch-to-first-submitted-frame timings and idle process CPU. The claim is specific to the Mac arm64 release-profile run: cold n=22, warm n=38, `script(1)` PTY wrapper, Hyperfine mean ± standard deviation; idle CPU is the default 14-worktree fixture over an 8-second settled window. Submission is not physical paint. The relative “fastest path” wording at `README.md:49` was edited to “For a no-build Linux x86_64 install”; no comparative speed claim remains. | measurement:`docs/performance-metrics.md` | evidence-backed |
| `LC-06` | Do not claim “no network calls” in launch copy; launch-day telemetry answer (`docs/launch/launch-day.md:206`) lists update, Git/provider, usage and media network activity. | cut: no absolute no-network promise is retained. | cut |
| `LC-07` | Do not claim sandboxing prevents every escape or protects all host data; README and launch-day sandbox copy are scoped to standard/sealed behavior and their documented limits. | cut: no universal escape or host-data protection promise is retained. | cut |
| `LC-08` | Start-here copy (`docs/launch/start-here-discussion.md:6-9`) calls thegn its own terminal multiplexer, with panes that survive client detach. | test:`crates/thegn-host/src/daemon/session.rs#pane_survives_detach_and_warm_reattaches` | evidence-backed |
| `LC-09` | README and start-here copy (`README.md:17`, `docs/launch/start-here-discussion.md:7`) describe worktrees as the project navigation unit with per-worktree tabs. | test:`crates/thegn-host/src/chrome_tests.rs#center_tabs_show_worktree_label_and_chips` | evidence-backed |
| `LC-10` | Feature-clip caption `worktrees-tabs` claims worktrees are grouped by project. | test:`crates/thegn-host/src/chrome_tests.rs#center_tabs_show_worktree_label_and_chips` | evidence-backed |
| `LC-11` | Feature-clip caption `panes-layouts` claims panes can be split and focused. | test:`crates/thegn-host/src/center.rs#split_wraps_the_target_leaf` | evidence-backed |
| `LC-12` | README command-palette copy (`README.md:175`) and feature-clip caption say registered keybinds and available actions can be found in the palette; “every action” and “complete, always-current reference” were removed. | test:`crates/thegn-host/src/palette.rs#command_palette_surfaces_every_registered_keybind` | evidence-backed |
| `LC-13` | Feature-clip caption `themes` says a theme change updates the workspace. | test:`crates/thegn-host/src/apps/mod.rs#theme_change_is_delivered_once_per_generation_and_invalidates_cache` | evidence-backed |
| `LC-14` | Feature-clip caption `sandbox-doctor` says sandbox readiness can be checked before launch. | test:`crates/thegn-host/src/build_cache.rs#doctor_separates_authority_inputs_and_contained_state` | evidence-backed |
| `LC-15` | Feature-clip caption `agents-sandbox` says configured agents launch in a sandbox; it does not promise all agent or batch execution is sandboxed. | test:`crates/thegn-host/src/agent_run.rs#autonomous_agent_bwrap_sandbox_commits_in_its_worktree_and_cannot_write_outside` | evidence-backed |
| `LC-16` | Feature-clip caption `merge-review` describes reviewing a branch and queueing it. | test:`crates/thegn-host/src/merge_driver.rs#enqueue_identity_unchanged_row_lands` | evidence-backed |
| `LC-17` | Feature-clip caption `search` says pane history can be searched for a matching line. | test:`crates/thegn-host/src/search.rs#search_walk_steps_forward_and_back_with_wrap` | evidence-backed |
| `LC-18` | Feature-clip caption `memory-badge` is limited to inspecting memory details. | test:`crates/thegn-host/src/detail_tests.rs#memory_popup_breakdown_has_available_then_optional_free` | evidence-backed |
| `LC-19` | Feature-clip caption `onboarding` describes setting up workspace paths. | test:`crates/thegn-host/src/onboarding.rs#paths_write_only_changed_values` | evidence-backed |
| `LC-20` | Feature-clip caption `remote-offload` says remote placement can be previewed without provisioning. | test:`crates/thegn-host/src/agent_exec_config.rs#remote_placement_creates_no_placeholder` | evidence-backed |
| `LC-21` | Launch-day merge-queue answer (`docs/launch/launch-day.md:201`) says queueing is enabled by default and is ungated until `gate_command` is configured. | test:`crates/thegn-core/src/config_tests.rs#merge_queue_defaults_enabled_without_a_gate_command` | evidence-backed |
| `LC-22` | Launch-day sandbox answer (`docs/launch/launch-day.md:202`) states the standard profile is the default. | test:`crates/thegn-core/src/config_tests.rs#sandbox_profile_defaults_and_env_overlay` | evidence-backed |
| `LC-23` | Launch-day sandbox answer (`docs/launch/launch-day.md:202`) limits the bwrap sealed-home result to hidden canaries and a usable worktree/Git, with bwrap and user-namespace prerequisites. | test:`crates/thegn-core/tests/sandbox_sealed_home.rs#real_bwrap_sealed_cannot_read_canaries_but_worktree_and_git_work` | evidence-backed |
| `LC-24` | README (`README.md:25`) says the local merge queue is built in and enabled by default. | test:`crates/thegn-core/src/config_tests.rs#merge_queue_defaults_enabled_without_a_gate_command` | evidence-backed |
