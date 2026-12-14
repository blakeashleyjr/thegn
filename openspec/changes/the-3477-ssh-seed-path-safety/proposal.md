# Keep SSH seed checkouts distinct and teardown scoped to them

A plain-ssh `data = "in_env"` worktree was seeded into
`$HOME/thegn-worktrees/<repo basename>/<worktree basename>`. Two repos or
worktrees with the same basename, or names that sanitize alike (`a b` and
`a-b`), shared one remote directory, and `env down` on either removed the
other's checkout. `env down` also removed any recorded absolute remote path
deeper than `/`, including checkouts thegn never seeded.

The seeded leaf now carries a short stable hash of the local worktree path, and
`env down` removes only a path in the seeder's own layout under the host's
`$HOME`. Any other recorded path is kept and only its location row is cleared.
Existing rows are not rewritten; checkouts seeded before this change still
match the removal layout.
