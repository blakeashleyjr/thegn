# THE-2822 client capability sampler lifecycle

Define the UI-owned lifecycle for the client-local performance sampler. Hidden
and paused demand parks an existing worker; close or loss of local placement
retires it asynchronously. A visible demand that returns during retirement waits
for completion instead of starting a second sampler.

This delta is the tracked behavior change for THE-2822-S1. Host relation remains
an input to the resolver, with the in-process UI supplying `Same` until the
separate THE-2821 connection work provides live relation state.
