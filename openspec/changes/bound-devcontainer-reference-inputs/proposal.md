# Bound devcontainer referenced input reads

The provider trust digest already covers the selected config, Dockerfiles, and
Compose references, but reading those files currently has no coherent byte
budget. Bind the visible devcontainer ID to the canonical repository path and
carry the selected config's file and parent identities through provider launch
and reuse. Bound the selected config to 1 MiB, each referenced file to 8 MiB,
and the complete digest closure to 64 MiB before allocating or hashing bytes.

This is a launch admission slice for THE-520. Repository worktree-generation
binding, referenced-file inode fencing, full typed path authority, durable
resource ownership, and legacy volume migration remain outside this slice.
