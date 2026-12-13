# Refuse pre-push refs with unrelated history

## Why

An old-history branch can look like a normal branch while sharing no commit
history with `origin/main`. Pushing it can publish many unrelated lanes.

## What changes

The pre-push gate checks branch updates for a merge base with the local
`origin/main` commit and refuses unrelated history. Tags and deletions remain
available, and `THEGN_ALLOW_UNRELATED_PUSH=1` provides an explicit override.
The guard is a git-hooks.nix hook whose script is resolved from the checkout at
runtime. Entering the development shell does not write into `.git/hooks`.

## Non-goals

- Refusing tag pushes or branch deletions.
- Blocking pushes when neither `origin/main` nor local `main` is available.
- Changing the repository's commit or merge policy.
