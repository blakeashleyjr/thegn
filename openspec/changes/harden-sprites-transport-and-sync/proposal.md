# Harden Sprites transport errors and sync uploads

## Why

A bug hunt (HUNT-svc-39, THE-3344) found that Sprites errors could show the
full request URL, a dropped connection on teardown left a paid sprite running,
and the sync upload could drop or rename local files without saying so.

## What changes

- Sprites transport errors keep only the provider, the operation and a
  category ("timed out", "could not connect"). They never include the request
  URL or its query.
- Destroy retries a timed-out or refused DELETE within its existing three
  attempts, as it already did for a transient 5xx, 429 or 408.
- The sync upload fails, naming the path, when the worktree walk hits an error
  or a file name is not valid UTF-8. The walk and reads run on the blocking
  pool.
- A checkpoint stream `ID:` line with no id is skipped. The `complete` line
  supplies the id instead.

## Impact

Sprites provider and the generic `data = "sync"` upload. No config key or
schema change. Help: sprites.
