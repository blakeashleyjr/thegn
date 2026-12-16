# THE-2822-S1 client performance capability

Move ownership of the UI process's performance sampler behind the client capability layer.
Resolve the sampler's local ownership from the current client scope and the relation supplied
for the active connection. Keep the in-process UI relation `Same` until connection state is
provided by THE-2821.
