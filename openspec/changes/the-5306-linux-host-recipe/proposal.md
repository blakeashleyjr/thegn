# Linux host recipe for `thegn serve` (systemd)

A plain Linux server can host a long-lived `thegn serve` as a thin recipe over
the host-neutral server: one systemd system unit with private state and runtime
directories, an always-restart policy and file and memory limits.

## Scope

- `packaging/linux-host/`: the unit and the recipe document, which covers admin
  commands and the encrypted seal key.
- `systemd-creds:NAME` accepts mode 0440. systemd grants a unit's `User=` access
  to its credentials through a POSIX ACL, whose mask shows as the group bits, so
  the seal key was refused under `User=thegn` on current kernels. The updated
  scenario is in `the-3731-aws-host-recipe`, which introduces that source.

## Out of scope

- Any change to the `thegn serve` contract, its options, or its endpoints.
- Installing the unit from the deb, rpm or AUR packages.
