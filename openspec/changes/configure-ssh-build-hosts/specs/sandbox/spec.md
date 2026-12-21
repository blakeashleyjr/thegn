### Requirement: SSH build hosts are configurable from the CLI

`thegn env create` and `thegn host add` SHALL accept SSH port, jump-host, and
transport options, persist them in the corresponding SSH config, and parse
embedded ports without truncating unbracketed IPv6 literals. Explicit jump
routes SHALL not share a destination-only SSH control socket. When SSH seeding
cannot read the remote home directory, the CLI SHALL surface a bounded and
sanitized SSH diagnostic while keeping unrelated errors generically redacted.

#### Scenario: SSH environment creation preserves routing options

- **WHEN** `thegn env create builder --provider ssh --ssh-host user@builder:60022 --jump-host user@mac --transport ssh` runs
- **THEN** the saved SSH config contains host `user@builder`, port `60022`, jump host `user@mac`, and transport `ssh`

#### Scenario: Jump routes do not share control sockets

- **WHEN** two SSH targets have the same destination but different explicit jump hosts
- **THEN** neither target attaches to a destination-only shared control socket

#### Scenario: SSH seed probe failure is actionable

- **WHEN** SSH cannot read `$HOME` while seeding a worktree
- **THEN** the CLI error displays the bounded and sanitized SSH stderr tail
