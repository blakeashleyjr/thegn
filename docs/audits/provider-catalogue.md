# Remote sandbox provider catalogue

Evaluations of remote sandbox services considered for Thegn. Evidence is
labelled by source type and date; documentation review alone does not qualify a
provider for live use.

## boxes.dev

- **Reviewed:** 2026-12-12 (vendor documentation).
- **Priority:** exploratory evaluation.
- **Verdict:** pursue a small interactive integration spike using a
  user-configured API automation; defer a native generic provider. Keep `dvb`
  as a user-operated attach path for developers who already own a boxes.dev
  account and project.
- **Supported use cases:** The workstation `dvb` CLI can create a devbox
  without starting an agent, list a project's devboxes, execute commands,
  transfer files, connect a shell, open an editor through `dvb ssh proxy`, and
  destroy a devbox. The CLI returns a stable `instanceId` for targeting and
  recommends idempotency keys for create and other mutating operations. An API
  automation can also start an agent thread on a fresh devbox or reuse a box
  that automation created. This supports interactive CLI work,
  user-directed attach to an existing box, and headless task runs after setup.
- **Authentication and scope:** documented workstation commands operate on
  signed-in projects and explicitly selected boxes. `dvb-onbox` operates on
  the current machine/project and specifically authorized delegated work. A
  project API automation can be configured by a user in the desktop app and
  then triggered headlessly with its generated bearer secret. The secret
  grants callers the automation's project access and usage allowance. Fixed
  request mode accepts only the saved task; configurable mode allows the
  caller to replace the task and select supported execution settings, so its
  authority is materially broader. This is a scoped service credential for
  API-triggered agent runs, but the human must create and activate the
  automation first. The reviewed docs do not show a general service account
  credential for arbitrary devbox lifecycle operations.
- **Stable identity, listing, and deletion:** `dvb devboxes list --project
  <fingerprint> --json` returns each machine's `instanceId`; the vendor says
  inventory is complete in one response. Create returns the generated machine
  name and ID. Destroy targets that ID within the project. Plain destroy only
  works on a box without threads; a separate destroy-and-archive operation
  preserves thread history while deleting. An API automation run returns its
  `devboxId` when startup reaches `thread_ready`, and an existing-box target is
  restricted to boxes created by that automation. Its status endpoint reports
  launch progress only. Listing is documented through the signed-in CLI, not
  the API automation credential; destruction is available through `dvb` or
  the automation's optional cleanup policy, not a documented general lifecycle
  endpoint.
- **SSH and transfer:** vendor CLI help documents `dvb connect`, `dvb cp`,
  `dvb ide`, and `dvb ssh proxy`; the SSH proxy handles the editor connection.
  The reviewed docs do not specify a stable raw SSH endpoint, proxy protocol,
  or machine-readable credential contract that Thegn could use directly.
- **Commercial terms:** the vendor pricing page lists a standard 4 vCPU / 8
  GiB / 100 GB box, a free trial with 20 box-hours, Starter at $19 per user
  per month with 50 box-hours, $0.40 per additional standard box-hour, and
  sleeping boxes as free. Prices and plan allowances can change; re-check
  before implementation or purchase.
- **Evidence and remaining limits:** vendor documentation reviewed on
  2026-12-12: [Agent command reference](https://boxes.dev/help/agent-command-reference)
  for identity, project scope, create/list/exec/destroy and idempotency;
  [Trigger an automation through the API](https://boxes.dev/help/automation-api)
  for bearer-secret scope, headless trigger, returned `devboxId`, status and
  automation-owned target restriction; [Create an automation](https://boxes.dev/help/create-automation)
  for the required user setup;
  [Install and use the CLI](https://boxes.dev/help/use-cli) for sign-in,
  connect, file transfer and SSH proxy; [Pricing](https://boxes.dev/#pricing)
  for resources and commercial terms. No service credential was tested, no
  account was provisioned, and the SSH proxy was not exercised. A spike still
  needs to establish whether the API-triggered box can be attached as a useful
  Thegn interactive worktree, and how ownership, cleanup, listing and SSH
  proxying behave end to end. Do not treat these documentation findings as
  verified live-provider behavior.

