# provider-native-exec

## ADDED Requirements

### Requirement: Exec sockets stay alive while idle

A Sprites exec socket SHALL send a WebSocket ping at least every 15 seconds
while the command runs, whether or not there is input, so an idle intermediary
does not close a quiet stream. A socket whose peer has answered a ping before
and then sends nothing for 45 seconds MUST be treated as dropped. A peer that
never answers pings MUST NOT be judged by silence.

#### Scenario: A quiet build keeps its stream

- **WHEN** a non-tty command prints nothing for minutes and the server answers
  pings
- **THEN** the client sends only keepalive pings and the session stays open

#### Scenario: A half-open socket is dropped

- **WHEN** the server answered a ping and then sends nothing for 45 seconds
- **THEN** the session ends without an exit status so the caller can reattach

### Requirement: Non-tty sprite-exec reattaches after a drop

When a non-tty `sprite-exec` stream ends without an exit status and the server
announced a session id, thegn SHALL reattach to that session with backoff
(1, 2, 4, 8 and 15 s, the budget renewed after a stream that lived 60 s),
asking the server to resume after the stdout and stderr payload bytes already
received. A reattach MUST NOT start the command again, and stdout MUST carry
only the remote's bytes; progress notices go to stderr. For normal exec and
`--attach`, a remote exit code in `0..=255` SHALL be the process exit status;
an out-of-range code SHALL map to process status `1`. `--status` SHALL apply
the same process exit policy to a finished session while printing the original
remote code in its status line.

The exec protocol has no stdin offset. When a stream drops after a session
accepted any forwarded stdin and before the peer confirmed reading the stdin
EOF, thegn MUST NOT reattach and SHALL exit nonzero with a message that piped
input may be lost. The confirmation is the pong to a ping sent after the EOF; a
successful socket write alone is not confirmation.

#### Scenario: A dropped held run resumes

- **WHEN** a held `sprite-exec` stream drops mid-build and the session survives
- **THEN** thegn reattaches with `output_offset` equal to the bytes received,
  and the run ends with the remote's exit status

#### Scenario: Remote exit code is outside the process status range

- **WHEN** normal exec, `--attach`, or `--status` receives a remote exit code
  outside `0..=255`
- **THEN** the process exits with status `1`, and `--status` prints the
  original remote code

#### Scenario: Reattach is exhausted

- **WHEN** every reattach attempt fails
- **THEN** `sprite-exec` fails with `exec stream ended without an exit status`
  and the last reattach error

#### Scenario: A drop may have lost piped stdin

- **WHEN** the stream drops after stdin chunks were queued or sent and before
  the peer confirmed the stdin EOF
- **THEN** `sprite-exec` exits nonzero with a message that input may be lost,
  and does not reattach

#### Scenario: A drop with no stdin at risk

- **WHEN** the stream drops before any stdin was sent, or after the peer
  confirmed the stdin EOF
- **THEN** `sprite-exec` reattaches as usual
