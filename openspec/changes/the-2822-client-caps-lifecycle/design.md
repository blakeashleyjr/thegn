# Design

`ClientCaps` keeps an active performance handle and, when close or scope loss
requests stop, a retiring handle. The retiring handle remains owned until its
worker reports completion. The worker sends a terminal wake after completion;
the event loop checks for completion and may then drop the finished join handle
and allocate a replacement. It never joins a running worker.

Only `Mode::Open` can create the first handle. Existing handles accept `Hidden`
and `Paused` modes and park in the sampler. `Closed` requests retirement. Same-
host `Server` defaults continue to select the local sampler route.
