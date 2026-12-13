# Tasks — the-3316-metrics-hunt-followups

- [x] 1. Registry tracks the previous Open-tick demand and treats newly demanded,
      non-absent, non-backing-off collectors as due; phase resumes afterwards.
- [x] 2. Add `ExecFailure::ReapFailed`; `Malformed` displays "malformed output";
      the GPU backend fallback treats both as an unusable backend.
- [x] 3. Split AMD core types at the largest adjacent max-frequency gap (>= 1.15x).
- [x] 4. `CpuFreqProbe` rediscovers its files when `online` changes.
