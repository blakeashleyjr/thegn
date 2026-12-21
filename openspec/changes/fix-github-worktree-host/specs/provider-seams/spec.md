# Provider seams: GitHub host from the worktree remote

## ADDED Requirements

### Requirement: GitHub expected host follows the worktree remote

When a GitHub issue invocation has no repository scope and no `GH_HOST`, and
the backend is anchored to a worktree, the adapter SHALL admit response URLs
on the host of the git remote `gh` resolves the repository from, after SSH
host-alias translation. A github.com remote, or one that yields no valid host,
SHALL keep the github.com default. A host-qualified repository or `GH_HOST`
SHALL continue to decide the host, and an unqualified repository SHALL mean
github.com regardless of the worktree remote.

#### Scenario: enterprise worktree without GH_HOST

- **WHEN** the anchored worktree's remote is `ghe.example` and neither a
  host-qualified repository nor `GH_HOST` is set
- **THEN** listing, searching and reading admit `ghe.example` URLs and the
  issue ids carry `ghe.example/owner/repo`

#### Scenario: explicit unqualified repository

- **WHEN** an unqualified `--repo owner/repo` is configured in an enterprise
  worktree
- **THEN** the adapter still expects github.com URLs

### Requirement: GitHub create titles are admitted locally

The GitHub adapter SHALL reject an empty, whitespace-only or multi-line title
on create with a policy error before invoking `gh`, as it does on update.

#### Scenario: multi-line create title

- **WHEN** a draft title contains a newline
- **THEN** create returns a policy error and `gh` is not spawned
