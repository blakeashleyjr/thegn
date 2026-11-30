# Tasks

## 1. Pure authority (core)

- [x] 1.1 `command_authority`: `CommandSpec`, `Receipt`, `admit_command`, `admit_service`, `after_unknown_submit`
- [x] 1.2 Tests: shared key across MCP and native shell, opaque pipeline whole, lifetimes, unsupported
      `start_service`, hint as preference, unknown-submit lookup before fallback

## 2. Follow-ups

- [x] 2.1a Route the existing MCP `tools.run` configured-command launch through `admit_command`; reject cwd outside its selected worktree
- [ ] 2.1 Catalog rows, control verbs and MCP `StateToolSpec`s for `run_command` and `start_service`
- [ ] 2.2 Route the stock harness shell boundary through `admit_command`
- [ ] 2.3 Receipt lookup, tail, result, cancel, renew and release
- [ ] 2.4 Return a private endpoint and expiry from `start_service` once live VM leasing ships
- [ ] 2.5 Host submit path: record the key before submit and call `after_unknown_submit` on an unknown result
- [ ] 2.6 Cost admission/receipt accounting and the small structured response shape
- [ ] 2.7 CLI and MCP fixtures; help page and RFC cross-links
