# Route sandbox notification pushes through the daemon

Pipeline workers need to report notifications while their host state directory
is mounted read-only. Give each launch a notification-only grant bound to its
worktree, then route `notify push` through the daemon before client startup can
open or drain host state.

The ordinary host-side CLI keeps its local database behavior. The general
control socket remains unavailable inside the sandbox.

## Contract

See the notification grant requirement in
[`openspec/specs/notifications/spec.md`](../../specs/notifications/spec.md).
