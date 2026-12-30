# PR Queue

## MODIFIED Requirements

### Requirement: A green pull request is merged under the forge's own rules

thegn SHALL treat a queued pull request as ready only when it is not a draft, has
no failing checks, and — when approval is required — carries an approving review
decision. By default thegn SHALL delegate the merge to the forge's auto-merge so
branch protection, required reviews, and any server-side merge queue remain
authoritative; it SHALL merge directly only when explicitly configured to, and
SHALL never merge when configured to stop at ready.

While `own_prs_only` is enabled, thegn SHALL merge or enable auto-merge only with
fresh forge proof that the viewer authored the pull request at its current head,
and SHALL check that proof again immediately before the forge write.

#### Scenario: A ready pull request is handed to the forge's auto-merge

- **WHEN** a queued pull request becomes ready, `merge_mode` is `auto_merge`, and
  fresh authorship proof passes when `own_prs_only` is enabled
- **THEN** thegn enables auto-merge on it and records the entry as ready, leaving
  the merge itself to the forge

#### Scenario: Direct merge only on request

- **WHEN** the same pull request becomes ready, `merge_mode` is `thegn`, and fresh
  authorship proof passes when `own_prs_only` is enabled
- **THEN** thegn merges it with the configured method

#### Scenario: Production admission refuses an unknown merge mode

- **WHEN** admitted config sets `merge_mode` to a value thegn does not recognise
  (for example `"readyy"`)
- **THEN** config admission refuses the value before PR queue behavior runs

#### Scenario: A tolerant load never enables a merge for an unknown mode

- **WHEN** a tolerant deserialization sets `merge_mode` to a value thegn does
  not recognise (for example `"readyy"`)
- **THEN** it warns and treats the value as `ready`, so it makes no merge write
  to the forge

#### Scenario: A draft is never merged

- **WHEN** a queued pull request is a draft, even with green checks and an approval
- **THEN** it is not merged and remains blocked as a draft

#### Scenario: Someone else's green pull request is not merged

- **WHEN** `own_prs_only` is enabled and fresh forge proof does not show that the
  viewer authored the pull request at its head
- **THEN** thegn neither merges it nor enables auto-merge, deletes no branch, and
  records the entry as ready with a note to merge it yourself

#### Scenario: Missing approval holds a pull request

- **WHEN** `require_approval` is set and a queued pull request has green checks but
  no approving review
- **THEN** it is not merged and is reported as awaiting review

Every direct or auto-merge SHALL be fenced to the evaluated PR head; a forge
that cannot fence the head SHALL refuse the merge.

The queue SHALL report a server merge-queue acceptance separately from a
pending direct request, an armed auto-merge, an unknown result, and a confirmed
merge. The `merged` JSON field SHALL contain only confirmed completions; the
additive `confirmed` field mirrors it for callers that prefer an explicit name.
UI and inbox merge notifications SHALL likewise report a PR as merged only
after the same PR identity is observed merged at the reviewed head. Pending
requests, armed auto-merge, and server-queue acceptance SHALL remain pending
notifications or status text.

#### Scenario: A head that moved before the merge is not merged

- **WHEN** the PR head changes after evaluation and before the merge
- **THEN** the PR is not merged, the row returns to watching, and thegn reports
  that the head moved before the merge and is refreshing

#### Scenario: A live lease observed during pre-effect re-attestation is not reported as needing a human

- **WHEN** pre-effect re-attestation reads a live PR-agent lease
- **THEN** that merge, CI rerun or agent dispatch is skipped, no status is
  written under the observed live lease, and the pass reports the row as blocked
  with an `agent_running` step rather than `needs_human`

#### Scenario: Server merge queue accepts the reviewed head

- **WHEN** a merge request is accepted and the same PR still reports the
  reviewed head with merge state `QUEUED`
- **THEN** the queue reports it under `queued`, leaves it pending confirmation,
  and does not count it as merged or as a generic direct request

#### Scenario: A follow-up read that omits the PR head is classified by the operation result

- **WHEN** a direct or auto-merge request succeeds and the follow-up read omits
  the PR head (empty `headRefOid`)
- **THEN** the queue reports the direct request as requested or the auto-merge as
  armed, not as stale, queued, or merged
- **WHEN** a direct or auto-merge request is definitively refused and the
  follow-up read omits the PR head
- **THEN** the outcome is reported as rejected
- **WHEN** the operation result is ambiguous and the follow-up read omits the PR
  head
- **THEN** the outcome is reported as unknown
- **WHEN** the follow-up read reports merge state `QUEUED` without reporting
  the reviewed head
- **THEN** the queue does not report server-queue acceptance and classifies the
  request from the operation result
- **WHEN** the follow-up read reports the PR `MERGED` but omits the head, or both
  the expected and observed heads are empty
- **THEN** the outcome is reported as unknown rather than confirmed

#### Scenario: A pull request closed during the merge request is recorded closed

- **WHEN** a direct or auto-merge request returns and the follow-up read of the
  same PR reports it `CLOSED` without a merge
- **THEN** the row is recorded `closed` with "closed on the forge without
  merging", counted as dropped, and not reported as requested, armed, merged, or
  needing a human; `pr merge` reports that the PR is closed and nothing was merged

#### Scenario: A row held for a human mid-pass receives no effect

- **WHEN** another dispatcher moves a queued row to `needs_human` after the pass
  loaded it and before a merge, CI rerun, or agent dispatch
- **THEN** the pre-effect re-attestation refuses the effect, the row stays
  `needs_human`, and the other dispatcher's reason stays in its detail

#### Scenario: Settled rows require explicit re-watch before effects

- **WHEN** a queue pass receives a row already in a settled status
- **THEN** merge, CI rerun, and agent dispatch are refused until a user
  explicitly re-watches the row

#### Scenario: An ambiguous merge result stays unknown

- **WHEN** a merge request may have reached the forge but no matching outcome
  can be read
- **THEN** the queue reports it under `merge_unknown` and does not count it as
  requested or merged

#### Scenario: A pending merge does not send a merged notification

- **WHEN** auto-merge is armed but the PR remains open
- **THEN** the inbox records the ready/pending state without a merged notification

#### Scenario: A confirmed merge sends a merged notification

- **WHEN** a later poll observes the same PR merged at the reviewed head
- **THEN** the inbox records a merged notification for that PR
