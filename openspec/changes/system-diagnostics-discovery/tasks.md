# Tasks

- [x] Route `keys list`, `keys validate`, and `keys hints` palette searches to
      the existing System → Keys view.
- [x] Route `logs tail` and `logs count` palette searches to the existing
      System → Logs view without invoking the CLI.
- [ ] Add a System Doctor report entry point using typed, redacted diagnostic
      data with platform and active-profile context and visible unavailable states.
- [ ] Add `doctor bundle` with an explicit destination, confirmation, the
      existing scoped bundle writer, and the resulting path; do not shell out or
      upload support data.
- [ ] Add isolated fixtures for bounds, redaction, unavailable probes, and
      bundle refusal/result.
- [ ] Exercise System and palette paths through TUI and native macOS entry
      points, including context, confirmation, result, and recovery.
