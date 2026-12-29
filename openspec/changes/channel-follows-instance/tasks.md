# Tasks

- [x] Pure resolution rule and the `channel` key in `thegn-core`.
- [x] Resolve from the owning instance in the host; warn and note in doctor.
- [x] Update help, README, CLI docs and the example config.
- [x] Read the opt-in from the owning instance's own `config.toml`; recognise
      instances through symlinked state roots; report the ignored variable on
      the real startup paths; update the daemon-mismatch recovery messages.
- [ ] Operator side (pending external delivery within THE-4039): lane units
      call `thegn --instance <x>`; retire `stg.sh`; record it in SCRIPT-AUDIT.md
      and the Dogfood project.
