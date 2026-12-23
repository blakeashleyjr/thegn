# Tasks — Harden proxy hunt follow-ups

## 1. Upstream and router

- [x] 1.1 Cap buffered 2xx bodies in the OpenAI, Azure OpenAI and Anthropic
      adapters and fail oversized bodies as network errors.
- [x] 1.2 Count one fall-through per stream attempt when the error body read
      fails.

## 2. Server

- [x] 2.1 Original THE-3320 task: authenticate `POST /usage` with the signed
      attribution key. Superseded by THE-3890, which requires a host-only
      usage-push token.
- [x] 2.2 Emit HELP/TYPE for every cooling-backend metric family.
