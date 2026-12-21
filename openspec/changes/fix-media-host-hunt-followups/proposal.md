# Fix media host hunt follow-ups

## Why

The HUNT-host-108 review found that an unavailable optional MPD credential can
disable all automatic media sources, credential resolution blocks Tokio worker
threads, and cover-art URL filtering admits several special-purpose address
ranges.

## What changes

- Under the Linux automatic backend, skip only the MPD source when its
  credential is missing or cannot be resolved; explicit MPD selection still
  fails closed.
- Resolve MPD credentials on Tokio's blocking pool.
- Reject benchmarking, protocol-assignment, local-use NAT64, and Teredo
  destination addresses during cover-art admission.
