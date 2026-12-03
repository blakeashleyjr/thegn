# Terminal-safe forge and CI output

Linear: THE-2999

## Why

Forge and CI providers supply text that reaches terminal rows, display cells,
notifications, and machine-readable CLI output. Sanitizing provider models
breaks exact refs and cache identity, while sanitizing only a subset of display
paths leaves output vulnerable to bidi and control characters.

## What changes

- Centralize terminal-sensitive character classification and retain display,
  log, and JSON encodings appropriate to each output boundary.
- Preserve provider values in PR status and panel models so refs, OIDs, and URLs
  remain valid for cache and identity comparisons.
- Sanitize human-readable forge issue, PR, queue, notification, CI, sidebar,
  panel, and desktop notification output.
- Keep JSON values lossless while escaping terminal-sensitive scalars.
- Preserve established CI log caret and Unicode-escape spelling while removing
  bidi and invisible formatting controls.

## Impact

- Roadmap: Cross-Platform Support & Verification; issue THE-2999.
- No config key, action, keybind, help page, capability, provider, or CLI verb
  changes.
- No SQLite schema change and no migration.
