# Bound bridge proc.list input vectors

`proc.list` currently accepts arbitrary path vectors and builds a response map
from them. Cap the number and aggregate size of paths so this operation cannot
produce an oversized response or unbounded path-processing work.

Linear: THE-312

## Scope

- Reject requests with more than 1,024 paths or more than 4 MiB of path bytes.
- Return a generic parameter error without echoing caller-provided paths.
- Keep accepted responses below the shared 64 MiB frame limit, including worst-
  case JSON escaping of path strings.
- Bound per-connection outbound notification frames and queues, pace aggregate
  notification wire bytes, and fairly service process and filesystem streams.
- Keep replies and process-exit control ahead of queued notifications, and wake
  notification producers when the connection closes.

## Non-goals

- Cross-process admission accounting and native-provider aggregate limits.
