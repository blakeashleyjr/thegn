# Remote sandbox provider catalogue

Evaluations of remote sandbox services considered for Thegn. Evidence is
labelled by source type and date; documentation review alone does not qualify a
provider for live use.

## boxes.dev

- **Follow-up documentation review:** 2026-12-12 (vendor documentation); the
  original THE-2307 baseline review was 2026-11-18.
- **Priority:** exploratory evaluation.
- **Verdict:** pursue a small interactive integration spike using a
  user-configured API automation; defer a native generic provider. Keep `dvb`
  as a user-operated attach path for developers who already own a boxes.dev
  account and project.
- **Supported use cases and setup:** There are three documented browserless
  execution paths after their initial human setup. An already signed-in
  workstation can run `dvb devboxes create` with a unique idempotency key; it
  creates a box without starting an agent thread. The workstation CLI can then
  list project devboxes, execute commands, transfer files, connect a shell,
  open an editor through `dvb ssh proxy`, and destroy a box. Initial setup is
  installing the CLI, signing in, and selecting a project; this is a
  developer-account path, not an unattended service credential. [CLI setup](https://boxes.dev/help/use-cli)
  · [Agent command reference](https://boxes.dev/help/agent-command-reference).
  A user can create and activate an API automation in the desktop app, then
  give its endpoint and bearer secret to a caller; alternatively, a user can
  authorize a project agent for three hours with `edit-automations` permission
  to create and activate it. Subsequent API calls need no browser, but each
  new-box run starts an agent thread, so this provisions a box only as part of
  starting agent work. [Automation setup](https://boxes.dev/help/create-automation)
  · [Automation API](https://boxes.dev/help/automation-api). A user can also
  connect an outside assistant to the vendor's project-scoped remote MCP
  service, sign in, authorize task control, and select projects. The assistant
  can then start tasks on fresh devboxes without a boxes.dev agent thread
  already being open, but it does not provision an unattached box: each task
  starts a coding-agent thread on the new box. This route requires initial
  user sign-in and project/permission authorization, and its authority follows
  the selected MCP permissions.
  [Outside-assistant connection](https://boxes.dev/help/remote-assistants).
- **Authentication and scope:** documented workstation commands operate on
  signed-in projects and explicitly selected boxes. `dvb-onbox` operates on
  the current machine/project and specifically authorized delegated work. A
  project API automation can be configured by a user in the desktop app and
  then triggered headlessly with its generated bearer secret, or set up by an
  authorized project agent. The secret grants callers the automation's
  project access and usage allowance. Fixed request mode accepts only the
  saved task. Configurable mode lets the caller replace the task and choose
  supported execution settings, so the agent can be directed to use its
  existing access on the box. The automation-created restriction applies to
  `existing_devbox` targets used to start a new thread. With an eligible
  `existing_thread` ID, the same configurable caller can send instructions to
  a user-owned thread in the same project that predates the automation, wake
  its sleeping box, and act with that agent's existing access. Treat the
  credential accordingly before giving it to an unattended service. The
  reviewed docs do not show a general service-account credential for arbitrary
  devbox lifecycle operations. [Automation API](https://boxes.dev/help/automation-api).
- **Stable identity, listing, and deletion:** `dvb devboxes list --project
  <fingerprint> --json` returns each project's `instanceId`; inventory is
  complete in one response. Project inventory does not establish which boxes
  Thegn created. The documented CLI create command requires an idempotency key
  and returns the generated machine name and ID. CLI destroy targets an ID
  within the project; plain destroy only works on a box without threads, and
  destroy-and-archive preserves thread history while deleting. Any Thegn
  provider would need to record ownership before creation and refuse to delete
  boxes absent from its ownership record, as required by [Thegn provider
  ownership rules](../extending/remote-provider.md). The automation API
  returns a `devboxId` after startup reaches `thread_ready`, and permits a new
  thread on an `existing_devbox` only when the automation created that box.
  The docs do not establish that API `devboxId` is interchangeable with CLI
  `instanceId`; verify that mapping before using CLI inventory or destroy for
  an automation-created box. For the recommended automation spike, the first
  run's cleanup setting governs retention; automatic cleanup keeps the box
  once another thread has started on it. The API status endpoint reports
  launch progress only. Listing is documented through the signed-in CLI, not
  the API automation credential. Keep user-owned attach targets outside
  Thegn's deletion scope. [Agent command reference](https://boxes.dev/help/agent-command-reference)
  · [Automation API](https://boxes.dev/help/automation-api).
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
  for bearer-secret scope, existing-thread access, headless trigger, returned
  `devboxId`, status, cleanup and automation-owned target restriction;
  [Create an automation](https://boxes.dev/help/create-automation) for user
  setup and temporary agent permission; [Outside-assistant connection](https://boxes.dev/help/remote-assistants)
  for MCP sign-in, selected projects and task control;
  [Install and use the CLI](https://boxes.dev/help/use-cli) for sign-in,
  connect, file transfer and SSH proxy; [Pricing](https://boxes.dev/#pricing)
  for resources and commercial terms. No service credential was tested, no
  account was provisioned, and the SSH proxy was not exercised. A spike still
  needs to establish whether the API-triggered box can be attached as a useful
  Thegn interactive worktree, and how ownership, cleanup, listing and SSH
  proxying behave end to end. Do not treat these documentation findings as
  verified live-provider behavior.
