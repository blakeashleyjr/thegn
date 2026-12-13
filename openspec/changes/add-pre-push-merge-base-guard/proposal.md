# Refuse pre-push refs with unrelated history

## Why

An old-history branch can look like a normal branch while sharing no commit
history with `origin/main`. Pushing it can publish many unrelated lanes.

## What changes

The pre-push guard checks branch updates for a merge base with `origin/main`
and refuses unrelated history. If `origin/main` is unavailable, it refuses
branch updates unless `THEGN_ALLOW_UNRELATED_PUSH=1` is set. Tags and deletions
remain available. Install the checkout-relative guard as Git's legacy pre-push
hook before installing the generated prek gates; this gives it the full update
stream before prek selects refs. Entering the development shell does not write
into `.git/hooks`.

## Non-goals

- Refusing tag pushes or branch deletions.
- Changing the repository's commit or merge policy.
