# Tasks — Return the real upstream failure from the model proxy

## 1. Router

- [x] 1.1 Collect a body-free summary of each lane attempt, buffered and
      streaming, across the primary and last-resort passes.
- [x] 1.2 Pass a unanimous 4xx through; otherwise report lanes and the earliest
      probe time.
- [x] 1.3 Record the dominant reason in the failure audit row.

## 2. Server

- [x] 2.1 Render the failure with its status and `Retry-After` on both surfaces.
- [x] 2.2 Reject unparsable JSON with 400 before routing.
