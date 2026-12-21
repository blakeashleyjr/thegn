# Add `[serve.iroh]` relay configuration

Linear: THE-3130 (M-REL-1)

## Why

Relays are configurable (decision D3). The default must never send traffic
through a third party: it is no relay, or a self-hosted `iroh-relay`. n0's
public relays are an explicit opt-in.

## What changes

- New `[serve.iroh]` table with `relay = "off" | "custom" | "n0"` (default
  `off`) and `relay_urls = []`.
- `config validate` rejects `custom` without at least one valid
  `https://host[:port]` URL, reporting each bad entry by index; rejects `n0`
  with explicit URLs (ambiguous); and warns when `off` carries URLs.
- Repo overlays cannot set `[serve.iroh]`, like the rest of `[serve]`.

## Impact

- Config surface only. Nothing reads the keys yet; M-REL-3 maps them to the
  listener. That slice also amends the control-plane requirement that direct
  Iroh pairing disables relays.
- Documented in `config/config.toml.example` and `docs/help/configuration.md`.
- Both keys are pinned out of the env overlay: serve authority is global user
  config only.
