# Bound devcontainer referenced input reads

The provider trust digest already covers the selected config, Dockerfiles, and
Compose references, but reading those files currently has no coherent byte
budget. Bound the selected config to 1 MiB, each referenced file to 8 MiB, and
the complete digest closure to 64 MiB before allocating or hashing file bytes.

This is a launch admission slice for THE-520. It does not claim repository
generation fencing, full build context closure, durable resource ownership, or
legacy volume migration.
