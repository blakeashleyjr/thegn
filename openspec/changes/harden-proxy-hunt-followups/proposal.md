# Harden proxy hunt follow-ups

Linear: THE-3320

## Why

The HUNT-proxy-2 bug hunt found that the model proxy buffers 2xx upstream
bodies without a size bound, counts one failed attempt as two fall-throughs
when an error body cannot be read, accepts unauthenticated `POST /usage`
pushes that replace the whole usage-headroom snapshot, and emits a metric
family without HELP/TYPE lines.

## What changes

- Bound buffered 2xx upstream bodies at 64 MiB in every wire adapter; an
  oversized body fails the attempt as a network error and the router falls
  through to the next lane.
- Record exactly one fall-through reason per stream attempt whose error body
  read fails, while the status still decides lane health.
- Require the signed attribution key on `POST /usage`; missing or invalid keys
  get HTTP 401 and leave the snapshot unchanged.
- Emit HELP/TYPE for `model_proxy_backend_next_probe_seconds` and keep each
  cooling-backend family's samples contiguous.
