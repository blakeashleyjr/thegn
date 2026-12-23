# macOS on-device evidence

This is the owner-run evidence gate for the Apple `container` CLI and the
Podman/Docker environments visible on the Apple-silicon Mac. It does not build
Thegn or upload evidence. The Mac run is required because Linux cannot verify
the native runtime's command dialect, network boundary, labels, or process
limits.

Run the hermetic helper checks anywhere:

```sh
just macos-ondevice-selftest
```

Run the live capture in an interactive Mac session after selecting a new,
private output directory:

```sh
just macos-ondevice "$HOME/spike-evidence/WS05-P0-01-$(date +%F-%H%M%S)"
```

The output directory must be private and owned by the current user. A run never
overwrites an earlier evidence file. The JSONL records macOS version,
architecture, commit, command status, output hash, and verdict; it omits raw
stdout/stderr. Raw case captures stay in the private output directory. They
receive basic username/path/host/address/image redaction, but may still include
runtime metadata that should not enter the repository. Review locally and
copy only the minimum whitelisted fields needed for a fixture or decision.
Never put credentials in `SPIKE_IMAGE` or the environment.

The Apple runtime cases use a per-run random network/container name. The host
reachability control binds a random port to one concrete interface address and
serves only a random canary response; it does not expose the current directory
or any user file. Cleanup is registered only for successfully created network
resources and targets only this run's random names. Podman and Docker probes
are read-only. If the process is forcibly killed before its trap runs, inspect
the exact per-run network/container name before removing it manually.

For the `network --internal` decision, the script first proves that a normal
container can start, reach an external IP directly (so DNS failure cannot look
like egress isolation), and reach the canary listener. An internal-network request counts as blocked only when the guest returns an
explicit network-denied error. Container startup failures, missing markers,
timeouts, listener failures, and missing host addressing are inconclusive.
The positive/negative decision must be reviewed against all per-case rows; a
nonzero command exit by itself is never evidence of isolation.

## Seatbelt primitives (WS05-P0-06)

`cases/seatbelt-primitives.sh` holds the hand-written `sandbox-exec -p` probes
for the 19 Seatbelt cornerstone cases (V-SB, V-PTY, V-PATH-03, V-HOME, V-UNIX-01,
V-NET-01/06, V-VIO-01, V-NEST-02, V-LOG-01). It uses the same JSON-lines runner
and redaction as the OCI cases. Run it from an interactive terminal, with a
second terminal tab open, on macOS 26.x Apple silicon and on macOS 15, and once
more as a non-admin user:

```sh
bash test/macos/cases/seatbelt-primitives.sh "$HOME/spike-evidence/WS05-P0-06-$(sw_vers -productVersion)-$(date +%F-%H%M%S)"
```

Attack rows (another terminal's tty, a unix listener outside the grant, a
deny-all network, firmlink spellings, the private-HOME canaries) run the same
command unsandboxed first. Their `-verdict` line is `pass` only when that
control worked and the sandboxed run was denied; a failed control or a timeout
is `inconclusive`, never a pass. The final line lists any V-PTY-07 or V-UNIX-01
failure as a blocker to raise at once. The script never prints the contents of
a real user file: the real `~/.ssh`, global preferences and `log show` are
probed with their output discarded or counted. The host's LAN address used by
V-NET-06 is redacted from the JSONL and kept in the private output directory.
