# SSH builder capacity policy

Add the `[env.<name>.builder]` policy table for SSH environments and a pure
resource-floor evaluator. The SSH job runner can consume this contract when
THE-2740 is integrated.

## Scope

- Parse and strictly validate free RAM, free disk and one-minute load floors.
- Reject the builder table on non-SSH environments.
- Default the disk floor to 10 GiB; keep the RAM and load floors disabled by default.

The runner integration, periodic polling, CLI, panels, notifications, doctor
integration and image lifecycle remain follow-ups.
