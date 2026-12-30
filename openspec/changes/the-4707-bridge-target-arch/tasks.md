# THE-4707 checklist

- [x] Select the bridge artifact by CPU, checking the ELF header of the bytes to push.
- [x] Probe the live sandbox's CPU before an install and skip the push on no match.
- [x] Configure the host Nix cache only where a compatible bridge can run.
- [x] Test that `aarch64` never resolves to the x86_64 file.
