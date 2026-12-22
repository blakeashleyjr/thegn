# Platform: native Windows

## ADDED Requirements

### Requirement: Windows sandbox helper requests use a bounded portable wire protocol

Core and the standalone Windows sandbox helper SHALL share the request, probe,
status and peer types of the serde-only `thegn-sandbox-proto` crate. The
protocol SHALL use version 1 and reject unknown request fields
(`deny_unknown_fields`) so version skew fails closed instead of dropping a
field. A network policy object SHALL also reject duplicate keys rather than
silently keeping the last value. The request JSON SHALL travel in numbered
`THEGN_WINSB_REQ_0..N` environment entries: each chunk at most 8 KiB, the whole
JSON at most 1 MiB, and chunk boundaries on Unicode scalar values so a UTF-16
conversion never meets half a surrogate pair. Decoding SHALL remove every
request-prefixed entry from the supplied environment before it validates
anything, including when decoding fails, so the request and any proxy URL or
lease token it carries never reach the workload environment. A decoded request
SHALL include an MXC policy if and only if its mode is `mxc`, and any CPU rate
SHALL be in `1..=10000`. A decoded
request SHALL also have a non-empty absolute Windows `argv[0]` and absolute
Windows paths in `cwd` and every MXC filesystem policy list, no NUL in any
string, no control characters in paths, profile, status or network policy
strings, and non-empty environment names without `=` or control characters.

#### Scenario: Request transport is bounded and scrubbed

- **WHEN** the helper decodes a chunked version-1 request
- **THEN** it receives the original Unicode request and the workload
  environment contains no `THEGN_WINSB_REQ_*` values

#### Scenario: Malformed transport is rejected without environment leakage

- **WHEN** request chunks are missing, duplicated, named with a non-decimal
  index, oversized or not valid JSON, or the request JSON contains a network
  policy object with a duplicate key
- **THEN** decoding fails with a fixed error that carries no request content,
  and all request-prefixed values are already removed from the environment

#### Scenario: Invalid sandbox policy constraints are rejected

- **WHEN** an MXC request omits its policy, a Job request carries an MXC policy,
  a request has a CPU rate outside `1..=10000`, or a request carries a relative
  path, a NUL, a control character in a path, profile, status or network policy
  string, or an invalid environment name
- **THEN** decoding fails with a fixed policy validation error after removing
  all request-prefixed values from the environment

### Requirement: Request diagnostics redact environment values and proxy URLs

The `Debug` output of `WinSandboxRequest`, `WinMxcPolicy` and `WinNetPolicy`
SHALL omit environment values and proxy URLs in both compact and pretty
formatting, because an environment value or a `ProxyOnly` proxy URL may carry
a workload secret or a lease token (B30). Environment names, the proxy peer and
other non-secret request fields SHALL remain visible for diagnostics.

#### Scenario: Debug output omits protected request fields

- **WHEN** a request with a workload environment value, its MXC policy, or a
  bare proxy-only network policy is formatted with `{:?}` or `{:#?}`
- **THEN** the environment value, the proxy URL and any lease token in it do
  not appear in the output, while environment names, the proxy peer and other
  non-secret fields do

### Requirement: Windows argv quoting matches the Windows parser contract

`win_cmdline::join` SHALL apply the `CommandLineToArgvW` rules: quote an
argument that is empty or contains ASCII whitespace (space, tab, line feed,
vertical tab, form feed, carriage return or `0x1C`..=`0x1F`) or a quote; double
the backslashes before an embedded quote and add one escape backslash; double
trailing backslashes inside a quoted argument; refuse NUL; and refuse a command
line longer than 32,766 UTF-16 units. `win_cmdline::split` SHALL implement the
fixture oracle for `CommandLineToArgvW` argument-tail parsing after `argv[0]`
as Wine's shell parser does: within a run of consecutive quotes the opening
quote counts, every third quote emits one literal quote, and the remainder
decides whether the quoted region stays open or closes, so a doubled quote
inside a quoted region emits one literal quote and closes it. This oracle
deliberately does not follow modern Microsoft C runtime quote-continuation
parsing, which keeps a quoted region open after a doubled quote.
`win_cmdline::split` SHALL serve only as the pure fixture oracle until the Wine
and native Windows comparisons are recorded, so its agreement with `join` is
not evidence about the real API.

#### Scenario: Quoting preserves argv fixtures

- **WHEN** argv fixtures containing empty strings, whitespace, quotes,
  backslashes and Unicode are joined and parsed by the fixture oracle
- **THEN** the original argv is recovered

#### Scenario: Consecutive quotes follow the CommandLineToArgvW modulo-three rule

- **WHEN** the fixture oracle parses a run of consecutive quotes, for example a
  doubled quote inside a quoted region followed by whitespace
- **THEN** it emits one literal quote per three quotes and uses the remainder to
  decide whether the quoted region stays open or closes, matching
  `CommandLineToArgvW` after `argv[0]` subject to the pending Wine and Windows
  API comparisons
