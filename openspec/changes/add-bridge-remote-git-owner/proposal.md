# Register generation-bound remote Git owners on the bridge

An authenticated bridge may register exactly one Git worktree generation for a
connection. The bridge retains the existing bounded mutation lock until the
owner is released or the connection ends. This establishes the authority
boundary needed by the parent remote-mutation transaction, without adding Git
argv to the bridge protocol or contacting a provider.

Remote mutation remains fail-closed until a transaction runner composes this
owner with a complete logical operation.
