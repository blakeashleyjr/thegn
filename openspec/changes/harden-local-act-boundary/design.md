# Design

`test/act_guard.py` is the launch boundary for `just act` and `just act-job`.
It refuses every execution before invoking act because no independent trusted
launcher or admission record exists. In particular, a clean HEAD and a digest
in the mutable checkout's `.actrc` cannot approve workflow/local-action source
or the OCI identity. THE-413's bootstrap artifact authentication is not a local
act OCI admission mechanism.

The hold also prevents act from loading `.env`, querying `gh auth token`,
mounting the host engine socket, using its default host action cache, local
Actions cache server, shared `act-toolcache`, or retaining a workspace across
revisions. Those paths need run-scoped disposable state and cleanup/quarantine
after failure, interruption, and credentialed execution before admission can
be enabled. Job listing is scoped to `.github/workflows/ci.yml` and
`pull_request`.
