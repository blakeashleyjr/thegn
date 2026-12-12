# Tasks — terminal-safe forge and CI output

## 1. Shared text policy and provider identity

- [x] 1.1 Share terminal-sensitive character classification with display and
      JSON adapters, including soft hyphen and interlinear annotation controls.
- [x] 1.2 Preserve exact PR provider fields and verify raw ref cache admission.
- [x] 1.3 Preserve established CI log escaping while adding bidi handling.
- [x] 1.4 Add regression coverage for panel and sidebar renderers, notification
      script quoting, CI table layout, and lossless terminal JSON.

## 2. Output boundaries and specification

- [x] 2.1 Sanitize forge issue, PR, queue, and notification output at human and
      JSON boundaries.
- [x] 2.2 Sanitize CI metadata as single-line display cells before layout.
- [x] 2.3 Update forge and CI requirements and record this behavior delta.
- [ ] 2.4 Run `just ci` (includes `openspec-validate`).
