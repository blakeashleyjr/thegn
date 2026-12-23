# Disk Lifecycle

## MODIFIED Requirements

### Requirement: Verified inactive lanes can be reclaimed explicitly

`thegn wt disk --lanes --apply` SHALL reclaim only the lanes the inventory classifies `eligible`: a build lane with a verifiable owner, no held Cargo lock, and no write inside the recent-activity window. It MUST re-read lane directory identity, kind, owner and branch, Cargo lock state, newest write, and measured bytes for each candidate immediately before removal. A candidate whose evidence changed, or is ambiguous, SHALL be retained and reported with the reason.

Removal SHALL take only regenerable build output: a checkout lane's `target/` subtree, leaving its `.git`, `Cargo.toml` and sources. A bare Cargo target dir SHALL be removed whole only when it carries an owner marker (`.thegn-lane-owner`) that proves the lane orphaned: `worktree_id` SHALL equal the absolute `creator_path` and identify a row in the worktree store; the creator path's parent directory exists, the creator path itself no longer exists, the marker shows no use inside the recent-activity window, the lane holds no `.git`, `Cargo.toml`, `src/` or `.rs` file, and it is idle with its Cargo locks free. A bare target dir without such a proof, including a marker for an unregistered or mismatched worktree, SHALL be reported `unknown` and kept. Cargo build locks SHALL be held across each removal, and a failed or partial removal SHALL make the command exit non-zero. Rebuild-cost measurement is a manual operator step. The selected checkout, other lanes, ordinary `target/` output, and lane evidence outside the removed output MUST remain untouched. The apply report SHALL include removed lane IDs and paths, apparent bytes actually removed, every lane left untouched with its reason, and cleanup duration. Removal SHALL be per lane so a partial run is retryable. Cleanup is opt-in and never runs automatically; omitting `--apply` stops future lane cleanup. The operator handoff SHALL record the bytes actually reclaimed, the skipped lanes, and the next comparable build's duration so rebuild cost can be compared with the recovered bytes.

When `[disk].shared_target_dir` is configured, the host SHALL prepare each
per-worktree Cargo target directory and atomically write its owner marker before
providing that path to Cargo. The marker's `creator_path` and `worktree_id`
SHALL both name the canonical absolute worktree path. An unreadable or
differently owned existing marker SHALL be preserved and SHALL NOT be treated
as ownership proof for another worktree. An owner marker SHALL be a regular
file no larger than 256 KiB (262144 bytes), including its JSON body and
trailing newline; the writer SHALL refuse to publish a larger marker, leaving
any existing marker unchanged, and the reader SHALL refuse oversized,
symlinked, or otherwise non-regular markers as ownership proof.

#### Scenario: Registered marked bare lane whose owner is gone

- **WHEN** a bare target lane's marker matches a registered worktree whose creator path no longer exists, the lane has been idle past the window, and it holds no sources
- **THEN** `--apply` removes the lane directory whole and reports its path and apparent bytes

#### Scenario: Marked bare lane whose owner exists

- **WHEN** a bare target lane's marked creator path still exists
- **THEN** the lane is reported with the owner named as the reason and removal leaves it byte for byte intact

#### Scenario: Stale or forged marker

- **WHEN** a bare target lane's marker names an unregistered worktree or its ID does not match its creator path
- **THEN** the lane is reported `unknown` with the marker verification reason and is never removed

#### Scenario: Unmarked or source-bearing bare lane

- **WHEN** a bare target lane has no owner marker, or holds `.git` or source files
- **THEN** the lane is reported `unknown` or `held` and is never removed

#### Scenario: A shared build target records its creating worktree

- **WHEN** thegn prepares a per-worktree shared Cargo target directory
- **THEN** the directory has an atomically written owner marker naming the
  canonical worktree path, and lane inventory verifies the marker before
  considering reclaim

#### Scenario: A lane activates between report and apply

- **WHEN** the dry run marks a lane eligible but a build lock is held or a file in the lane is written before apply
- **THEN** apply skips the lane, reports it as held with the fresh evidence, and removes nothing from it

#### Scenario: Ownership changes after report

- **WHEN** the lane's own checkout is replaced or switched to another branch after the dry run
- **THEN** apply leaves the lane untouched and reports the changed ownership

#### Scenario: Cleanup partially succeeds

- **WHEN** one candidate is removed and another is held
- **THEN** the report states the bytes actually removed and the reason the held lane was skipped, and a later apply can reclaim the still-eligible lane without relying on the earlier pass
