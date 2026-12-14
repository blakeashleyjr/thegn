## MODIFIED Requirements

### Requirement: SSH worktree commits can be pulled back and cleaned up

For an SSH env whose worktree is recorded at a remote path, `thegn env pull`
SHALL fetch the remote branch and fast-forward the local lane branch only when
the remote head is a descendant and the local checkout is clean. A divergent
or locally dirty checkout SHALL be retained in a scratch ref and reported
without moving the lane branch. `thegn env down` SHALL use the same pull gates,
retain the remote directory when the pull cannot safely advance the local
branch, and otherwise remove the remote directory and clear its recorded
location so a later `env up` can seed it again. `thegn env down` MUST remove a
remote directory only when it has the seeder's layout,
`$HOME/thegn-worktrees/<repo>/<worktree>` under the host's own `$HOME`, and its
physical parent remains inside that seed tree; for any other recorded path it
SHALL keep the directory and only clear the recorded location. It MUST
preserve a legacy checkout while another worktree row records the same SSH
target and path, and MUST NOT reap sessions before removal eligibility is
established. A seeded checkout's `<worktree>` name SHALL include a stable
64-bit digest of the local worktree path and fit within a 255-byte POSIX path
component. The digest makes collisions unlikely but does not make them
impossible. A bwrap SSH config override SHALL be set only when the effective
mount mapping exposes the generated config at the exact path passed to `ssh
-F`.

#### Scenario: Pull commits from an SSH worktree

- **WHEN** an SSH worktree has a commit absent from its local lane branch and
  that commit descends from the local tip
- **THEN** `thegn env pull` fast-forwards the local lane branch to that commit

#### Scenario: SSH teardown preserves a divergent worktree

- **WHEN** the remote SSH worktree has diverged from the local lane branch
- **THEN** `thegn env down` reports the divergence and keeps the remote
  directory for reconciliation

#### Scenario: SSH teardown removes a pulled worktree

- **WHEN** the remote SSH worktree is up to date or fast-forwards the local
  lane branch
- **THEN** `thegn env down` reports the pull result and whether the remote
  directory was removed, and clears the recorded remote location

#### Scenario: SSH teardown keeps a checkout thegn did not seed

- **WHEN** the recorded remote path is not
  `$HOME/thegn-worktrees/<repo>/<worktree>` on the host
- **THEN** `thegn env down` leaves that directory in place and only clears the
  recorded remote location

#### Scenario: Same-named worktrees seed into distinct checkouts

- **WHEN** two local worktrees share a repo basename and worktree basename, or
  their names sanitize to the same string
- **THEN** each is seeded into its own remote directory

#### Scenario: SSH teardown preserves a checkout reached through a symlink

- **WHEN** the seed root or repository component is a symlink to a directory
  outside the seed tree
- **THEN** `thegn env down` keeps the outside checkout and does not reap its
  sessions

#### Scenario: SSH teardown preserves a shared legacy checkout

- **WHEN** another worktree row records the same SSH target and remote path
- **THEN** `thegn env down` clears only the current location row and preserves
  the shared checkout without reaping its sessions

#### Scenario: Bwrap SSH config uses a visible path

- **WHEN** an ancestor mount maps the generated SSH config to a different
  sandbox path
- **THEN** the SSH config override is not set
