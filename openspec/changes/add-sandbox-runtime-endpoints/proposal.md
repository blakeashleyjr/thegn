# Capture sandbox runtime evidence

Linear: THE-2069

## Why

Sandbox endpoint presets and parsers need captures from real runtime products.
Unverified context names and daemon output must not qualify a product preset.

## What changes

- A support script captures redacted runtime diagnostics under the requested
  output directory and keeps separate results for each Docker context.
- Docker event capture is opt-in, uses only a locally available image, labels
  the scratch container uniquely, and removes only containers found by its
  created ID or that invocation's label.
- The decision record lists the available evidence and keeps unsupported or
  unqualified product rows as candidates.

WS02-P3-01 completes the endpoint design around this evidence stub.
