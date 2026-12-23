# lsp Specification

## Purpose

TBD - created by archiving change add-generic-lsp-registry. Update Purpose after archive.

## Requirements

### Requirement: Cancellation callbacks are scoped to their waiter

`CancelToken::on_cancel` SHALL return a registration handle that unregisters its
callback when dropped. Waiters SHALL retain that handle only while they are
waiting, so completed, timed-out, or admitted work does not accumulate callbacks
on a reused token.

#### Scenario: A completed admission releases its cancellation callback

- **WHEN** a queued admission returns after cancellation or timeout
- **THEN** its cancellation callback is removed from the token while callbacks
  for active waiters remain available for cancellation

### Requirement: Arbitrary language servers are declared in one registry

thegn SHALL treat `[[lsp.servers]]` as a full server registry, not an
override table: an entry MAY declare any language key (`lang`), the file
`extensions` it serves, the `language_id` sent in `textDocument/didOpen`
(defaulting to the key), and the server `command`/`args`. The built-in
servers (rust, typescript, tsx, javascript, python, go) MUST be expressed as
registry entries in the same shape, and a user entry with a built-in key
MUST override the built-in field-wise with today's semantics preserved: an
override command is used as given, a built-in default command is used only
when its binary is on PATH, and `command = ""` disables the language. "On
PATH" means an executable file: on Unix a same-named file without an execute
bit MUST be skipped and the PATH walk MUST continue past it, so doctor and
resolution agree with what a spawn would find. A non-built-in entry with no
`extensions` MUST be rejected by config validation.

#### Scenario: A non-executable shadow on PATH is skipped

- **WHEN** a non-executable file named `rust-analyzer` precedes an executable
  `rust-analyzer` on PATH
- **THEN** the built-in rust server resolves (the later executable is found),
  and with only the non-executable file present doctor reports it Missing

#### Scenario: A non-built-in server is registered

- **WHEN** config declares `[[lsp.servers]]` with `lang = "zig"`,
  `extensions = ["zig", "zon"]`, `command = "zls"`
- **THEN** opening a `.zig` file resolves the `zig` registry entry and the
  LSP consumers (diagnostics, symbols, hover) use `zls` for it

#### Scenario: Existing override entries keep their semantics

- **WHEN** config declares `[[lsp.servers]]` with only
  `lang = "rust"`, `command = "my-ra"` (no new fields)
- **THEN** Rust files use `my-ra` with the built-in extensions and
  language id, exactly as the override behaved before the registry

#### Scenario: Disabling a language still works

- **WHEN** an entry sets `command = ""` for a key
- **THEN** no server is resolved for that key and its consumers take their
  documented fallbacks

### Requirement: Files resolve to servers by extension

thegn SHALL resolve a file to a registry entry by its extension, and the
resolver MUST be pure logic (unit-testable without I/O). When two entries
claim the same extension, config validation MUST flag the collision naming
both entries, and at runtime the first-declared entry MUST win so a bad
config degrades instead of failing.

#### Scenario: Extension resolves to the declaring entry

- **WHEN** a registry entry declares `extensions = ["rb"]`
- **THEN** `lib/foo.rb` resolves to that entry's key

#### Scenario: A collision is flagged but does not break resolution

- **WHEN** two entries both claim `ext = "x"`
- **THEN** `thegn config validate` reports the collision naming both keys,
  and at runtime files resolve to the first-declared entry

#### Scenario: A superseded duplicate key with a nonempty normalized extension list does not collide

- **WHEN** two entries share a key and a later one declares a different nonempty `extensions` list after normalization
- **THEN** validation SHALL use only the later list for that key, as the
  runtime registry does, and SHALL NOT report the earlier list's extensions
  as colliding with another entry

### Requirement: Server lifecycle is lazy, warm, and per-worktree

thegn SHALL keep one server instance per `(worktree root, registry key)`.
A server MUST NOT be started eagerly: the first request for a key spawns
and initializes it off the event loop, and the instance stays warm across
tab switches until shutdown or idle eviction. At its next idle sweep, the
supervisor SHALL evict a server that has been unused for 30 minutes, whose
root is not the active worktree, and that no request is holding; a later
request SHALL start it lazily again. The sweep runs off-loop at most once a
minute after a hydration apply. A spawn or initialize failure MUST be cached
per key so a missing server is not
respawned on every request, and clients MUST be shut down when the supervisor
is dropped. thegn MUST NOT start a local server for a worktree whose recorded
location is ssh or provider, or whose selected execution environment resolves
to a remote provider. While LSP is enabled, such a request SHALL fail with
`RemoteWorktree` before admission, without invoking the process starter or
caching a negative slot, and Symbols and hover SHALL report "no language
server for remote worktrees". Placement SHALL be checked again after
admission and before local startup, and existing slots SHALL be retired when
a root's effective placement changes to remote. When placement cannot be read
or an environment selection is unresolved, the request SHALL fail without
starting a server. Server-hosted LSP for remote worktrees, including the
bridged stdio transport for registry entries, is deferred to THE-3716.
Requests SHALL be admitted FIFO per worktree root,
with at most four in flight and sixteen queued. A request beyond those limits
SHALL fail with `Overloaded`. The supervisor SHALL cap live and starting
server processes at 64 host-wide, 32 per worktree root, and 16 per registry
key across roots. Unavailable and failed negative-cache slots SHALL NOT
consume these process caps. A start refused by any instance cap SHALL fail
promptly with a bounded error and SHALL NOT invoke the process starter. Closing or
evicting a slot SHALL release its instance capacity.
Callers coalesced behind a start SHALL be released with not-available when
that slot is closed, its root is retired, or its registry entry is reconfigured,
even if the initializer has not returned yet.

#### Scenario: First use spawns off the loop

- **WHEN** the first symbols request for a worktree's Zig file arrives
- **THEN** the `zig` server is spawned and initialized off the event loop,
  and subsequent requests for that `(root, key)` reuse the warm client

#### Scenario: A missing server is cached, not respawned

- **WHEN** a registry entry's command is not found at spawn
- **THEN** the failure is cached for that `(root, key)` and later requests
  fail fast to their fallbacks without a new spawn attempt

#### Scenario: Remote worktree skips the local starter

- **GIVEN** a worktree root whose recorded location is ssh or provider
- **WHEN** a language client is requested for it
- **THEN** the process starter is not invoked, the result is
  `RemoteWorktree`, and no slot exists for that root

#### Scenario: Retiring a start releases coalesced callers

- **WHEN** callers are waiting for one server start and its worktree closes
  before initialization finishes
- **THEN** the waiting callers fail with not-available immediately, and a
  late initializer result cannot restore the retired slot

#### Scenario: An idle server for another worktree is evicted

- **WHEN** a server has been unused for 30 minutes, its root is not the
  active worktree, and no request is holding it
- **THEN** the next idle sweep shuts it down and reaps it, and a later
  request starts it lazily again

#### Scenario: Requests are admitted per worktree root

- **WHEN** four requests are in flight and sixteen more are queued for one
  root, then another request for that root arrives
- **THEN** the admitted requests run in FIFO order and the additional request
  fails with `Overloaded`

#### Scenario: Host-wide server cap refuses excess starts

- **WHEN** 64 live or starting language servers already exist across roots
- **THEN** another start is refused without invoking its process starter, and
  closing one existing server allows a later start; while the host has at
  least 48 live or starting servers, the active worktree's LSP health row
  reports the host-wide server and worktree-root counts

#### Scenario: An overloaded lookup is reported, and superseded lookups are cancelled

- **WHEN** outline, references, or hover is requested while that worktree's
  language server is overloaded, or an in-flight lookup is superseded by leaving
  references with Esc or changing the active worktree, including while its
  server lookup is coalesced behind another request's initializer
- **THEN** outline and hover report `language server busy` on the status line,
  references show it as the view note, and a superseded lookup returns
  `Cancelled` and releases its admission slot even if the shared initializer
  continues and later completes successfully

### Requirement: Requests are gated by negotiated server capabilities

thegn SHALL retain the `capabilities` object from each server's
`initialize` result and MUST NOT send a request whose corresponding
provider capability the server did not declare; the request instead fails
with the same not-available error a missing server produces, flowing into
the consumer's documented fallback. The capability check MUST be pure
logic tolerating the boolean-or-object union the LSP spec allows, and an
absent or malformed capabilities object MUST gate every optional method
off rather than sending blind.

#### Scenario: An undeclared method is never sent

- **WHEN** a server's `initialize` result declares no `hoverProvider`
- **THEN** hover requests for its files return not-available without
  touching the wire, and the hover popup falls back exactly as if no
  server were running

#### Scenario: A declared capability object counts as support

- **WHEN** a server declares `documentSymbolProvider` as an options object
  rather than `true`
- **THEN** the gate treats document symbols as supported and the request is
  sent

### Requirement: Hover prose wraps to terminal cells at grapheme boundaries

thegn SHALL wrap hover prose to the available terminal-cell width, splitting
overlong words only between grapheme clusters so rendered text does not exceed
the popup width or separate a combining mark from its base.

#### Scenario: Wide characters cannot overflow the hover popup

- **WHEN** hover prose contains an overlong word of CJK characters
- **THEN** each rendered line stays within the configured cell width

#### Scenario: Combining marks stay with their base

- **WHEN** a word ends with a combining sequence at the wrap boundary
- **THEN** the base and combining mark remain on the same rendered line

### Requirement: Features degrade by language tier

thegn SHALL degrade per language tier: a language with both a tree-sitter
grammar and a server gets LSP-backed features with tree-sitter fallbacks
and semantic-graph edges; a registry-only language gets LSP-backed
features with no tree-sitter fallback and MUST NOT get semantic-graph
edges (entity spans require a parser); an unregistered language keeps the
non-LSP fallbacks. No tier failure may surface as an error on the primary
path — absence degrades silently to the next provider.

#### Scenario: Registry-only language outline

- **WHEN** a registry-only language's server answers `documentSymbol`
- **THEN** the Symbols section shows the server's outline; if the server is
  missing or gated, the section shows its empty state rather than a wrong
  regex parse

#### Scenario: Graph edges stay tree-sitter-tier

- **WHEN** the semantic-graph builder processes a diff in a registry-only
  language
- **THEN** no edges are written for it and the blast-radius surfaces degrade
  per the semantic-graph capability

### Requirement: `thegn doctor` reports the LSP registry

`thegn doctor` SHALL include an LSP section listing every registry entry —
built-in and user-declared — with its key, the extensions it claims, the
resolved command or `missing`, and whether `[lsp].enabled` or a
`command = ""` entry masks it. The probe MUST be existence-only: doctor
MUST NOT spawn a server.

#### Scenario: Doctor lists resolution state

- **WHEN** `thegn doctor` runs with one built-in resolvable, one built-in
  missing from PATH, and one user entry
- **THEN** the LSP section shows all three with their keys, extensions, and
  resolved-or-missing state, and no server process is started

### Requirement: Local servers use the shared resource ceilings when available

thegn SHALL wrap locally spawned language-server argv with the shared
background resource wrapper so servers join `thegn.slice` under
`[sandbox.limits]` when the wrapper can target that slice. In best-effort mode,
the server SHALL still start when the local scope cannot join the shared slice;
thegn SHALL log that aggregate containment was not applied. With
`[lsp].require_containment = true`, thegn SHALL refuse to start a local server
that cannot join the slice. An unpublished slice policy permits the normal
launch in best-effort mode because no aggregate policy is active. Bridged
(`from_io`) servers are bounded by their sandbox and MUST NOT be wrapped by the
host.

#### Scenario: A hungry server is bounded by the slice

- **WHEN** the slice policy is published and a local server is spawned
- **THEN** its process runs inside `thegn.slice` and counts against
  `cpu_total`/`memory_total` alongside panes and background jobs

#### Scenario: Best-effort launch continues without containment

- **WHEN** the slice policy is unpublished, or is active but the local scope is
  unusable or cannot be placed in `thegn.slice`, and containment is best-effort
- **THEN** the server starts normally; if an active policy could not be applied,
  thegn logs a warning

#### Scenario: Required containment refuses an outside-slice launch

- **WHEN** a local server cannot join `thegn.slice` and
  `[lsp].require_containment = true`
- **THEN** the server is not started and the request reports why

#### Scenario: Requiring containment cancels starts in flight

- **WHEN** a config reload sets `[lsp].require_containment = true` while a
  local server start that passed the best-effort gate is still in flight
- **THEN** that start is retired and its server is torn down rather than
  installed as a live, uncontained server

### Requirement: Local server launches isolate credentials and attest executables

thegn SHALL start local language servers from an empty inherited environment,
passing only the typed process and toolchain allowlist. Credential, Git-targeting,
loader-injection, runtime-injection, and thegn-control variables MUST be absent
unless a future explicit broker grant authorizes a narrowly scoped value. Before
spawn, the host SHALL resolve the configured command from absolute paths and
record its canonical path, owner/mode, size, modification time, and SHA-256
digest together with the supervisor generation. Immediately before spawn, the
host SHALL refuse to launch if the executable identity changed. Secrets MUST
NOT appear in argv, diagnostics, process metadata, or initialization options.

#### Scenario: Credentials are removed from a local server environment

- **WHEN** a local language server starts while credential, Git-targeting, or
  loader-injection variables are present in the host environment
- **THEN** the server receives only allowlisted process and toolchain variables

#### Scenario: Replaced executable is refused

- **WHEN** the executable bytes change after resolution but before spawn
- **THEN** the server does not start and the launch reports an attestation failure

### Requirement: Registry commands resolve only from trusted config layers

Because a registry entry is subprocess argv that runs on first use, thegn
MUST NOT execute `[[lsp.servers]]` commands sourced from a worktree-local
config layer: until config trust resolution lands, worktree-layer entries
SHALL be ignored with a status-line notice, and once it lands the trust
decision governs.

#### Scenario: A worktree-local entry does not auto-run

- **WHEN** a checked-out worktree carries a config file declaring an
  `[[lsp.servers]]` entry
- **THEN** the entry is ignored, a status notice says why, and no command
  from that file is spawned

### Requirement: JSON-RPC request and response correlation

The LSP reader SHALL accept signed integer IDs representable as `i64` and
string JSON-RPC request IDs, echo server-request IDs without changing their
type, and correlate client responses only by integer IDs. A response with
`error: null` SHALL be accepted only when
it also contains a `result` member. When a bounded scan rejects a frame, it
SHALL recognize escaped spellings of the top-level `method` key so a server
request cannot fail an unrelated client request that shares its integer ID.

#### Scenario: String server-request IDs are echoed and fractional IDs ignored

- **WHEN** the server sends a request with a string ID and a request with a
  fractional numeric ID
- **THEN** the string ID is echoed in the reply and the fractional ID is not
  accepted as a request ID

#### Scenario: Null error requires a result member

- **WHEN** a response has `error: null` and either omits `result` or includes
  `result: null`
- **THEN** the omitted-result response is a protocol error and the explicit
  null result completes successfully with `null`

#### Scenario: Escaped method key preserves request correlation

- **WHEN** an over-budget server request with a colliding integer ID spells
  `method` using JSON Unicode escapes, followed by a valid response for that ID
- **THEN** the rejected request does not remove the pending waiter and the
  valid response completes it

### Requirement: Bounded shared framed decoding

LSP and bridge readers SHALL use bounded header, body, buffer and dispatch work limits and SHALL terminate a malformed framed stream without guessing a new frame boundary.

#### Scenario: Unterminated header

- **WHEN** the peer sends a header with no separator up to the header cap
- **THEN** decoding SHALL return a typed terminal protocol error and release buffered bytes

#### Scenario: Bytewise delivery

- **WHEN** a valid frame arrives one byte at a time
- **THEN** decoding SHALL examine input with amortized linear scan and move work

#### Scenario: Many buffered messages

- **WHEN** more than 64 complete frames are buffered
- **THEN** the blocking reader SHALL yield between bounded batches without losing buffered frames or waiting for more input

#### Scenario: Protocol closure

- **WHEN** the decoder rejects malformed framing
- **THEN** LSP and bridge clients SHALL close their reader and release existing pending request waiters, and the bridge agent SHALL stop accepting following requests

#### Scenario: Over-budget or unparseable message

- **WHEN** a framed body is within the framing cap but exceeds the JSON bounds
- **THEN** the client SHALL recover only its top-level envelope with a linear scan: a server-to-client request (top-level `method` plus a complete integer or recoverable string `id`) SHALL be offered a JSON-RPC `-32600` error reply; a response SHALL fail only the pending request whose `id` is exactly that integer (a fractional, exponent, or malformed `id` matches none)
- **AND** the reply SHALL be serialized within the 64 MiB outbound body cap and admitted only when the bounded writer queue (64 messages, 64 MiB total queued body bytes) has capacity; when admission fails, the reply may be dropped and the stream remains open

#### Scenario: Poisoned request table

- **WHEN** the pending request table's lock has been poisoned by a panicking holder
- **THEN** the reader and writer SHALL keep using the table, so a closed stream still latches closed and releases every waiter

### Requirement: Bridge requests and batch replies preserve usable wire results

The bridge agent SHALL accept a request with an omitted `params` field as a
request with null params, allowing method validation to return an
id-correlated error instead of silently dropping the request. An `exec.batch`
response SHALL fit within the framed body limit, including the response
envelope. The bridge SHALL preserve each result's display `stdout` when the
complete response fits; when necessary to fit the frame, it MAY omit display
`stdout` while retaining byte-exact `stdout_b64`, which the client SHALL use
to restore the display field.

#### Scenario: Request omits params

- **WHEN** a bridge request has an `id` and `method` but no `params`
- **THEN** the agent returns an error response carrying that same `id` when
  the method rejects null params

#### Scenario: Batch output fits only when display copies are omitted

- **WHEN** a batch's complete serialized response exceeds the frame body limit
- **THEN** the agent omits display `stdout` as needed to fit while preserving
  `stdout_b64`, and the client restores the complete stdout for every result

#### Scenario: Batch output fits with display copies present

- **WHEN** a batch's complete serialized response, including the envelope,
  fits within the frame body limit
- **THEN** the wire response preserves the display `stdout` for every result

### Requirement: File URI conversion preserves platform path identity

LSP OS-path identities SHALL use typed file-URL conversion. Conversion SHALL
preserve non-UTF-8 Unix path bytes and use native Windows drive and UNC forms.
Inbound identities SHALL be bounded absolute `file:` URIs; unsupported schemes,
remote Unix authorities, credentials, ports, query/fragment components,
invalid escapes, encoded separators, and control bytes SHALL be rejected.
Returned locations SHALL retain their lexical worktree scope classification.
Decoded locations and diagnostic document identities SHALL retain OS paths
losslessly in service projections and publications; conversion to display
text SHALL occur only when projecting into string-based UI models.
Queue loss marks for malformed diagnostic publications SHALL preserve the
decoded OS path identity as well. Reference rows for locations outside the
worktree SHALL be marked as outside; worktree analysis SHALL NOT automatically
traverse those locations.

#### Scenario: Non-UTF-8 Unix path round trip

- **WHEN** an absolute Unix path contains a non-UTF-8 filename byte
- **THEN** its file URI percent-encodes that byte and typed decoding restores
  the original OS path bytes

#### Scenario: Server results retain non-UTF-8 paths

- **WHEN** a server returns a location or diagnostics publication for an
  absolute Unix file URI containing a percent-encoded non-UTF-8 filename byte
- **THEN** the service location and diagnostic publication retain the decoded
  OS path bytes, even when a later UI projection needs display text

#### Scenario: Lost publication for a non-UTF-8 document

- **WHEN** a diagnostics publication for a file URI containing a
  percent-encoded non-UTF-8 filename byte exceeds the JSON bounds
- **THEN** the loss is marked for that decoded OS path, superseding its pending
  publication, rather than for the whole stream

#### Scenario: Malformed diagnostics retain non-UTF-8 document identity

- **WHEN** an oversized or malformed diagnostic publication names a document
  with a percent-encoded non-UTF-8 Unix filename byte
- **THEN** the queue's loss mark targets the same OS path identity without
  converting it through lossy display text

#### Scenario: Outside-worktree references are marked and not traversed

- **WHEN** a server reports a reference in a dependency or toolchain outside
  the worktree
- **THEN** its reference row shows an outside-worktree marker, while worktree
  analysis does not follow the reference automatically

#### Scenario: Platform file URI handling

- **WHEN** a local LSP server reports a drive or UNC file URI on Windows
- **THEN** typed decoding maps it to the corresponding Windows path; a remote
  authority on Unix is rejected

#### Scenario: Ambiguous file URI

- **WHEN** a server returns a URI with an unsupported scheme, ambiguous
  authority, query, fragment, invalid escape, or encoded path separator
- **THEN** the location is rejected instead of being treated as a path

### Requirement: Diagnostics queue bounds apply fair eviction across roots

Pending diagnostics publications SHALL be bounded by both a document count and
retained bytes, and ready roots SHALL be served round-robin so a root flooding
unique documents cannot starve a quiet one. When an admission exceeds either
bound, the queue SHALL evict the oldest pending publication of the root with
the greatest combined pressure across both bounds, counting the incoming
publication in its root, so a root flooding either many small documents or a
few large publications pays for its own excess instead of evicting a quiet
root's pending publication. If the incoming root is heaviest and has no older
pending publication, the incoming publication SHALL be rejected as a capacity
loss. Ties SHALL prefer the incoming root and then the smallest root path, and
every eviction SHALL be accounted as a loss and recorded as an incomplete mark
rather than silently dropped.

#### Scenario: Quiet root survives a flood of large publications

- **WHEN** one root fills most of the byte bound with a few large publications
  while another root holds many small pending documents
- **THEN** evictions take the flooding root's oldest publications and the quiet
  root's documents remain deliverable

#### Scenario: Quiet roots survive a flood of small documents

- **WHEN** multiple quiet roots each hold a few large pending publications
  occupying most of the byte bound and another root streams many distinct
  small publications
- **THEN** evictions take the flooding root's oldest publications rather than a
  quiet root's large publication, and each quiet root's pending publications
  remain deliverable

### Requirement: Lost diagnostics remain visibly incomplete until resynchronized

When a diagnostic loss cannot be marked per document because the mark budget
is exhausted, the host SHALL mark the stream wide and retain that loss until
every stored document covered at escalation has received a complete
publication, or the stream is retired. Complete publications for unrelated
documents SHALL NOT clear the escalated loss.

#### Scenario: An unrelated document completes after loss escalation

- **WHEN** document-mark capacity is exhausted and another document in the
  same stream receives a complete publication
- **THEN** the escalated stream loss remains visible until all stored documents
  covered by the escalation have completed publication
