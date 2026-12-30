# THE-4707 checklist

- [x] Select the bridge artifact by CPU, checking the ELF header.
- [x] Probe the sandbox CPU before an install and skip the push on no match.
- [x] Test that `aarch64` never resolves to the x86_64 file.
