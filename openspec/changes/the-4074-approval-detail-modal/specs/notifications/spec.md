# Notifications

## MODIFIED Requirements

### Requirement: Approval requests are attention notifications

An approval request SHALL be stored as an `agent_attention` notification row
without a schema change. The Lead MUST NOT be able to resolve it.
Phone approval pushes SHALL use only topics with `env:` or `file:` token
references that resolve in the current environment, across both legacy push
fields and named sinks. A public topic or an unresolved/refused token ref MAY
remain configured for ordinary notifications, while `thegn doctor` warns that
it cannot carry phone approvals.

For a lane approval request, the full requested commit SHALL match the exact
`HEAD` of at least one readable dispatch checkout for that issue and stage; a
missing or otherwise unreadable checkout SHALL not veto a match at another
readable checkout.

The Notifications section SHALL show an Approvals group header and `y`/`n`
approval hints in Full view whenever an approval request is visible.
The Lead review chord SHALL open Notifications in all-repos scope, using the
same action as the shared Lead approvals chip. After that scope's hydration is
accepted, the view SHALL focus the first pending approval row and enable row
mode. Resolved requests and requests covered by a live grant SHALL not be
selected, and an empty pending queue SHALL leave approval review disabled.

Enter, `y` and `n` on a pending approval row SHALL open one modal showing the
issue, stage, short and full commit, the worktree branch's cached diffstat,
worktree, approval kind, age, grant lifetime and complete trusted description,
with the description first. The kind (lane land, rule arming, automation
proposal or outward action) names what an approval would do. A request does not
record who raised it, so the modal SHALL say that the requester is not recorded
rather than infer one. The decision SHALL be made only by picking approve or
reject in that modal, with the cursor starting on cancel and no time window. The
keys that open the modal SHALL NOT answer the request inside it. Opening the modal SHALL NOT run
git or read the database on the event loop, and SHALL NOT show the requester's
own message. A request without a trusted description MUST NOT be approvable
from the panel: `y` SHALL be refused with a reason and the modal SHALL offer no
approve choice. The panel SHALL re-check that the request is still pending, and
still trusted when approving, before it sends the decision.

#### Scenario: Lead requests approval

- **WHEN** the Lead calls `approvals.request`
- **THEN** a pending `agent_attention` notification exists and `approvals.list`
  shows it

#### Scenario: Approval is visible in Full panel view

- **WHEN** an approval request is visible in the Notifications section at Full
  width
- **THEN** the list labels the Approvals group and the footer explains the `y`
  approve and `n` reject actions

#### Scenario: Lead reviews pending approvals across repos

- **WHEN** the user invokes the Lead review chord or selects its approvals chip
- **THEN** both actions open Notifications in all-repos scope, wait for that
  scope's hydration, and focus the first pending approval row with row mode on
- **AND** when the accepted all-repos queue is empty, no row is selected for
  approval review

#### Scenario: Public notification topic cannot carry an approval nonce

- **WHEN** push is configured with a public topic and an enabled command inbox
  allows `approvals.redeem`
- **THEN** ordinary notifications remain configured, the daemon skips phone
  approval delivery, and Lead readiness reports the approval limitation

#### Scenario: Approval detail opens in a modal

- **WHEN** the user presses Enter, `y` or `n` on a pending approval row with a
  trusted description
- **THEN** a modal shows the request's details with approve, reject and cancel,
  and cancel selected
- **AND** nothing is resolved until approve or reject is picked, however long
  the modal stays open

#### Scenario: The opening key is held down

- **WHEN** the user holds or repeats `y` or `n` on a pending approval row
- **THEN** nothing is resolved

#### Scenario: A long description is shown whole

- **WHEN** a rule arming request has a description longer than its list row
- **THEN** the panel keeps the complete description and the modal wraps it,
  including the action and autonomy level at its end

#### Scenario: Unverified request cannot be approved

- **WHEN** the user presses `y` on an approval row with no trusted description
- **THEN** no modal opens and the status line says why the approval is refused
- **AND** Enter or `n` opens a modal that offers only reject and cancel
