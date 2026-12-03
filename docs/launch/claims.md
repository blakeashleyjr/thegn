# Launch claims ledger

This ledger covers claims in the tracked public launch surfaces: `README.md`
and `docs/launch/`. The issue-named `launch-story.draft.md` and
`README.launch-draft.md` are not present in this checkout, so they have no
additional copy to audit here. Add each claim from those drafts before using
them publicly.

`evidence-backed` rows cite a Rust test by its function name. The drift test
checks that the cited function remains in the workspace. `cut` rows record
wording that must stay out of launch copy until the stated evidence exists.

| ID | Claim or wording | Evidence / disposition | Status |
| --- | --- | --- | --- |
| `LC-01` | A client can exit and the session remains available for reattachment. | test:`sigkilled_client_leaves_session_pid_and_screen_intact_for_relaunch` | evidence-backed |
| `LC-02` | The starter configuration selects the standard sandbox profile by default. | test:`starter_config_documents_the_standard_sandbox_default` | evidence-backed |
| `LC-03` | Sealed bwrap hides home canaries while the worktree and Git remain usable. | test:`real_bwrap_sealed_cannot_read_canaries_but_worktree_and_git_work` | evidence-backed |
| `LC-04` | The sealed-home allowlist binds files only and excludes directories and symlinked entries. | test:`allowlist_binds_files_only_and_new_credential_names_are_denied` | evidence-backed |
| `LC-05` | Any speed or latency claim, including target numbers, in public launch copy. | cut: no release measurement is published in the tracked launch materials. | cut |
| `LC-06` | “No network calls” or equivalent wording. | cut: README and launch-day notes describe update checks, Git/provider polling, and media network access. | cut |
| `LC-07` | A claim that sandboxing prevents every escape or protects all host data. | cut: standard is an accident guard; the security model documents its limits and no comprehensive escape proof is cited. | cut |
