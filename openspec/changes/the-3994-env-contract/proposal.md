# THE-3994 environment contract

## Why

The tree used about 400 `THEGN_*` names with no list of what they are or who
may set them. A config key could be set from the environment only through a
hand-written line, and about 600 keys were pinned as having none. The pi
extension read `THEGN_PANE_ID`, which nothing sets.

## What changes

- `env_contract::REGISTRY` lists every `THEGN_*` name with a class and a
  description. A test keeps it complete, and the `environment-variables` help
  page is generated from it.
- `THEGN__SECTION__KEY` sets a config key, after the hand-written names and
  before `--set`. `GENERIC_DENY` holds the keys that stay in reviewed config:
  the policy keys the old ratchet file recorded, plus other keys that hold
  credentials or endpoints, or decide trust, isolation or spending.
- The hand-written overlay is frozen, and `test/env-overlay-ratchet.txt` is
  deleted.
- Daemon sessions, forks and agent launches receive `THEGN_CONTRACT=1`.
- The pi extension reports the session id as its pane.

## Impact

- Affected specs: `config`.
- Existing `THEGN_<SECTION>_<KEY>` names keep working.
- J §3.6 env-only settings, including `THEGN_GIT_READ_TIMEOUT_SECS`, are part
  of this change and are promoted to typed config keys.
