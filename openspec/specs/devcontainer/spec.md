# devcontainer Specification

## Purpose

TBD - created by archiving change cache-demanded-devcontainer-probes. Update Purpose after archive.

## Requirements

### Requirement: OCI devcontainer builds require placement transport before provisioning

When a devcontainer requests an OCI image build, thegn SHALL refuse a placement
without control transport before inspecting, removing, or creating containers.
The standalone image-build operation SHALL enforce the same transport
requirement before spawning a runtime command.

#### Scenario: Build requested for a transport-less placement

- **WHEN** an OCI build is requested for an agent-only placement or a provider
  placement without control transport
- **THEN** provisioning is refused before any runner call or container change

#### Scenario: Build requested for a placement with control transport

- **WHEN** an OCI build is requested for a placement with control transport
- **THEN** provisioning proceeds and the image build runs through that control
  transport

### Requirement: Devcontainer CLI discovery is bounded and stable

CLI discovery and the demand-only diagnostic cache SHALL use the same PATH
candidate ordering and skip non-executable PATH entries. Relative PATH entries
SHALL be anchored to the discovery working directory, Windows candidates SHALL
follow PATHEXT, and oversized candidate lists SHALL be rejected before
filesystem probing.

#### Scenario: Relative PATH discovery is independent of pane cwd

- **WHEN** PATH contains `./bin` and the devcontainer CLI is discovered from a
  working directory different from the pane's worktree
- **THEN** discovery and the cache select the executable under the discovery
  working directory, regardless of the pane cwd

#### Scenario: Non-executable earlier PATH entry is skipped

- **WHEN** an earlier PATH directory contains a non-executable file named for
  the devcontainer CLI and a later PATH entry is executable
- **THEN** discovery and cached probing select the later executable

#### Scenario: Oversized Windows candidate lists are refused

- **WHEN** PATHEXT contains more candidates than the fixed search bound
- **THEN** discovery refuses the input without probing or truncating it

### Requirement: Diagnostic CLI probes follow eligible demand

Model hydration SHALL avoid discovering or executing the devcontainer CLI when its existing selected-config status classifier determines that no selected config is eligible for that provider. Trust and source precedence SHALL remain authoritative.

#### Scenario: Unrelated, refused or pending worktree

- **WHEN** no devcontainer is selected, selection is disabled/invalid/ambiguous, policy cannot be honored, or any required approval is pending
- **THEN** hydration performs zero capability probes and preserves the existing truthful status.

#### Scenario: Repeated eligible demand

- **WHEN** concurrent or repeated eligible requests have matching current command inputs and a fresh cached diagnostic
- **THEN** they share at most one capability producer and reuse only that matching generation's result.

#### Scenario: Inputs change during a probe

- **WHEN** environment, cwd or executable identity changes, including a return to an earlier key after intervening demand
- **THEN** stale completion is not published and waiters reobserve their own inputs before returning a cached result.

### Requirement: Capability diagnostics retain bounded ownership

Version probes SHALL have a fixed two-second deadline and a 16 KiB bound per output stream, a single retained capability slot and a separate retained reaper from Git probes. The original Git budget and failure semantics SHALL remain intact.

#### Scenario: Hung or inherited output pipe

- **WHEN** a helper fails to finish or a descendant retains an output pipe
- **THEN** the caller receives bounded degraded status, unfinished ownership retains capability capacity, and unrelated Git capture/reaping remains available.

#### Scenario: Executable becomes a special file

- **WHEN** a selected executable is replaced with a FIFO before identity opening
- **THEN** the diagnostic refuses the nonregular identity without waiting for a FIFO writer.

### Requirement: Provider digest and startup paths are representable

The provider SHALL read digest inputs through a read-capable regular-file opener
and refuse nonregular inputs promptly. It SHALL refuse executable, selected OCI
engine (`--docker-path`), workspace, and snapshot paths that cannot be
represented as UTF-8 before starting `up` or constructing an `exec` command.

#### Scenario: Digest input becomes a special file

- **WHEN** a config or referenced digest input is nonregular, including a FIFO
- **THEN** the provider refuses it promptly without blocking for a writer.

#### Scenario: CLI paths cannot be represented as UTF-8

- **WHEN** the executable, workspace, or provider snapshot path is not valid UTF-8
- **THEN** preparation refuses startup before the `up` child can start.

#### Scenario: Selected OCI engine path cannot be represented as UTF-8

- **WHEN** the selected OCI executable (`--docker-path`) is not valid UTF-8
- **THEN** preparation refuses startup before the `up` child can start and
  `exec` refuses to construct an argv with a lossy engine path.

### Requirement: Startup capture preserves bounded operation custody

Devcontainer startup SHALL reserve one controller-owned operation before constructing its provider, preserve stdout-null and exit-status semantics, concurrently capture stderr with a 2 MiB ceiling, and bound caller waiting by one checked ten-minute deadline. Unfinished workers, pipes and their immutable config context SHALL retain admission independently of Git and capability-probe work.

#### Scenario: A noisy or inherited startup pipe

- **WHEN** stderr exceeds its ceiling or a pipe remains open after the caller deadline
- **THEN** startup returns a held unknown outcome and retains exact unfinished custody without another startup admission or automatic resource deletion.

#### Scenario: Cancellation races with spawn

- **WHEN** cancellation wins before the final spawn claim
- **THEN** no CLI child starts; if the claim already won, any uncertain completion remains held and cannot be overwritten by success.

### Requirement: Uncertain startup effects cannot trigger automatic fallback

The actual launch decision SHALL distinguish positively not-started outcomes from possible resource effects. Only positively pre-spawn failures MAY preserve existing OCI fallback; nonzero exit, post-spawn timeout/failure and abandoned success SHALL halt automatic fallback/retry within the owning controller lifetime.

#### Scenario: Nonzero exit with a descendant-held diagnostic pipe

- **WHEN** a started CLI exits nonzero and a descendant retains stderr
- **THEN** the operation is nonreusable before the owner awaits diagnostic EOF, and the unchanged caller deadline produces a held outcome with no OCI continuation.

#### Scenario: Successful output is abandoned before publication

- **WHEN** a successful result is not committed to the session registry
- **THEN** the same fixed entry retains the snapshot and uncertain operation instead of treating result delivery as accepted completion.

#### Scenario: Retry overlaps disposal after a pre-spawn refusal

- **WHEN** a previous startup reports `NOT_STARTED` while its owner is still disposing resources and another retry arrives
- **THEN** the retry preserves the `NotStarted` disposition, waits only within the bounded disposal interval without holding the reservation mutex, and revalidates the prior slot before admitting a new operation.

#### Scenario: Startup failure diagnostics contain terminal formatting

- **WHEN** bounded stderr contains blank or formatting-only lines, Unicode control characters, or terminal control strings
- **THEN** startup selects the last useful sanitized diagnostic line and keeps interim processing proportional to newly read bytes while publishing the completed summary under a short diagnostic lock.

#### Scenario: Registry insertion unwinds before acknowledgement

- **WHEN** a new session displaces an old session and publication unwinds immediately after insertion
- **THEN** the displaced session remains in pre-admitted custody, no provider/snapshot destructor runs on the publisher, and startup admission remains held.

### Requirement: Repo devcontainer selection and parsing is deterministic and non-executing

thegn SHALL give `.devcontainer/devcontainer.json` precedence over
`.devcontainer.json`, and SHALL consider sorted
`.devcontainer/<name>/devcontainer.json` variants only when neither primary
file exists. It SHALL parse the selected file as JSONC, including line and
block comments and trailing commas, without executing code, starting a
container, or performing network I/O. Block comments separate adjacent tokens,
and an unterminated block comment is a parse failure. Lifecycle command,
forwarded-port, and mount polymorphic forms SHALL be normalized for later
phases. For shorthand
mounts, bare `readonly`/`ro` and values `true`/`1` SHALL mean read-only, while
explicit values `false`/`0` SHALL mean writable. A read or parse
failure MUST apply no partial overlay and MUST be surfaced without preventing
the worktree from opening.

#### Scenario: JSONC is normalized without side effects

- **WHEN** the selected file contains comments, a trailing comma, an integer
  `forwardPorts` entry, and an argv lifecycle command
- **THEN** parsing produces normalized values and performs no process or
  network operation

### Requirement: Devcontainer file references stay below the worktree

thegn SHALL refuse absolute paths, parent traversal, and symlink components in
repo-authored Dockerfile, build-context, Compose-file, and Compose-relative file
references before lowering them to provider paths. A reference that would
remain inside the worktree after resolving `..` is still refused; external
resource access requires a separate canonical capability. A resolved reference
path that is not valid UTF-8 SHALL be refused before it is lowered to a
provider path.

#### Scenario: A contained parent traversal is refused

- **WHEN** a devcontainer or Compose file references `../Dockerfile` or
  `../compose.yml`
- **THEN** the reference is skipped with a bounded path-policy warning and no
  provider path is produced

#### Scenario: A non-UTF-8 resolved reference is refused

- **WHEN** a repo-authored Dockerfile, build-context, Compose-file, or
  Compose-relative reference resolves to a path that is not valid UTF-8
- **THEN** the reference is refused or skipped with a path-policy diagnostic
  and no provider path is produced

#### Scenario: Malformed JSONC is visible and applies nothing

- **WHEN** the selected file is malformed
- **THEN** its selection is reported as invalid with the parse reason, no
  devcontainer overlay is applied, and the worktree can still open

### Requirement: Variant selection is explicit when discovery is ambiguous

thegn SHALL allow a top-level repo setting `devcontainer = "<name>"` to select
a `.devcontainer/<name>/devcontainer.json` variant. The selector SHALL grant no
trust to the selected content. Selector matching SHALL compare the selector
directly against the relative path and variant directory name rather than a
lossy Unicode conversion, so a non-UTF-8 variant name MUST NOT match. When
multiple variants exist without a selector, or a selector matches no candidate,
thegn MUST apply none and MUST surface the selection failure rather than
guessing.

#### Scenario: Ambiguous variants apply nothing

- **WHEN** `.devcontainer/a/devcontainer.json` and
  `.devcontainer/b/devcontainer.json` exist and no selector is set
- **THEN** both candidates are reported, the status is `ambiguous`, and no
  overlay is applied

#### Scenario: A selector chooses but does not approve

- **WHEN** the repo sets `devcontainer = "b"` and variant `b` requests an image
- **THEN** variant `b` is selected and its `devcontainer.image` request remains
  pending until separately approved

#### Scenario: A non-UTF-8 variant name cannot match by replacement

- **WHEN** a `.devcontainer/<name>/devcontainer.json` variant directory name is
  not valid UTF-8 and the selector is the Unicode replacement character
- **THEN** the variant is not selected and the selection failure is reported

### Requirement: Host-affecting categories use canonical trust-on-first-use approvals

thegn SHALL create separate canonical trust requests for `image`, `build`,
`compose`, `mounts`, `ports`, `lifecycle`, and `features`. A category without a
matching persisted approval MUST remain pending and MUST NOT apply, while
other independently approved categories may apply and the worktree may open.
Changing the canonical request SHALL require a new approval. The `features`
request SHALL include each feature's options and `overrideFeatureInstallOrder`,
not only the feature ids. The `lifecycle` request SHALL keep each command's
form, so an argv array and a shell string never share an approval, and its
summary SHALL show argv elements shell-quoted. Literal
`containerEnv` and `remoteEnv` entries SHALL apply without a category approval,
but invalid environment-variable names MUST be dropped.

#### Scenario: Lifecycle code awaits approval

- **WHEN** an unapproved repo declares `postCreateCommand`
- **THEN** no lifecycle command runs and `devcontainer.lifecycle` is reported
  as pending

#### Scenario: Editing an approved request re-prompts

- **WHEN** an approved devcontainer image value changes
- **THEN** the new canonical `devcontainer.image` request is pending and the
  changed image is not used until approved

#### Scenario: Changing feature options re-prompts

- **WHEN** an approved feature's options or `overrideFeatureInstallOrder`
  change
- **THEN** `devcontainer.features` is pending and no feature install runs
  until approved

#### Scenario: Argv and shell lifecycle forms are distinct

- **WHEN** a lifecycle command changes between `["sh","-c","a b"]`,
  `["sh","-c","a","b"]` and the shell string `sh -c a b`
- **THEN** each form is a distinct `devcontainer.lifecycle` request

### Requirement: Host environment substitution is allowlisted and non-secret

thegn SHALL support workspace folder and basename substitutions,
`${containerEnv:NAME}`, stable `${devcontainerId}`, and
`${localEnv:NAME}`, each with an optional `:default` suffix. The default is
everything after the first colon following the variable name. Unknown
substitution expressions SHALL remain verbatim. `${localEnv:NAME}` MUST read
the host value only when `NAME` appears in the effective
`sandbox.env_passthrough`; otherwise the result SHALL use the default (or empty
when absent) and the bare variable name, but never its value, SHALL be
reported as blocked. Unset container variables also use the default; a
set-but-empty value remains empty. In the native path, explicitly declared
`containerEnv` values are available to `${containerEnv:NAME}` lookups; image-
provided container values are unavailable. The native path SHALL use the
path-preserving worktree mount for its workspace substitutions.

#### Scenario: A blocked local variable cannot cross into the container

- **WHEN** `containerEnv.TOKEN` is `${localEnv:GH_TOKEN}` and `GH_TOKEN` is not
  in effective `sandbox.env_passthrough`
- **THEN** `TOKEN` receives an empty value and diagnostics name `GH_TOKEN`
  without revealing its host value

#### Scenario: A devcontainer identifier is stable per selected path

- **WHEN** the same repo root and selected config path are resolved in two
  sessions
- **THEN** `${devcontainerId}` has the same value in both sessions

### Requirement: The native fallback applies the supported container subset with user precedence

For an approved container source, the native OCI path SHALL support a pullable
`image`, a Dockerfile `build` with context/args/target, or a compose file and
service/run-services selection. It SHALL fold supported mounts, forwarded
ports, environment, lifecycle, and features onto the existing sandbox and host
provisioning seams. Trusted user configuration MUST retain precedence for
image, backend, profile, and network; mounts, ports, and environment are
additive. A non-OCI backend MUST NOT claim to honor an image/build/compose
source, and its backend honorability MUST be visible. Docker build-argument keys
that are empty or contain `=` MUST be skipped with a warning. The image-build
progress phase MUST close with a failure event when the runtime command cannot
spawn or exits unsuccessfully. On an unsuccessful build it SHALL report the
last non-blank line of stderr, retaining at most a fixed byte bound and marking
a truncated line, or a generic failure message when no non-blank line is
available.

#### Scenario: A trusted user image wins

- **WHEN** trusted config pins an image and an approved devcontainer declares
  another image
- **THEN** the trusted user image remains effective

#### Scenario: A non-OCI backend does not claim a container source

- **WHEN** an approved devcontainer image resolves with a bwrap or host-family
  backend
- **THEN** doctor reports degraded backend honorability rather than reporting
  the container source as honored

#### Scenario: Invalid build-argument keys are warned and skipped

- **WHEN** an approved build declares an empty argument key or one containing
  `=`
- **THEN** the invalid arguments are omitted from `--build-arg` and each key is
  reported in a devcontainer warning

#### Scenario: Build spawn failure closes progress

- **WHEN** the image build phase opens but the runtime command cannot spawn
- **THEN** the progress stream emits a failure event before returning the error

#### Scenario: Build failure reports a bounded last non-blank stderr line

- **WHEN** the image build command exits unsuccessfully and writes stderr
- **THEN** the progress failure event and returned error name its last non-blank
  line, truncated with a marker when the line exceeds the fixed byte bound, or
  a generic failure message when stderr has no non-blank line

### Requirement: Lifecycle frequency uses existing one-time and per-pane hooks

With lifecycle approval, thegn SHALL map `initializeCommand` to the host-side
one-time prepare hook. It SHALL run `onCreateCommand`,
`updateContentCommand`, and `postCreateCommand` as ordered one-time container
provisioning steps. It SHALL map `postStartCommand` and `postAttachCommand` to
the existing per-pane `init_script`, executed before each pane shell, because
the multiplexer has no distinct attach event.

#### Scenario: postCreate is one-time and postStart is per pane

- **WHEN** an approved config declares both `postCreateCommand` and
  `postStartCommand`
- **THEN** postCreate participates in the container's one-time provisioning
  sequence and postStart runs through init_script for each pane shell

### Requirement: Native feature installation has bounded ordering claims

With `devcontainer.features` approved, thegn SHALL plan enabled feature OCI
artifacts after toolchain provisioning and before one-time lifecycle commands,
map scalar feature options to the install environment, fetch in-container with
`oras` or the curl fallback, and invoke `install.sh`. A feature ref with an
explicit `localhost/` registry SHALL preserve that registry instead of
defaulting to `ghcr.io`, and a digest-selected feature ref SHALL retain its
`@` digest selector when rendered for `oras`.
`overrideFeatureInstallOrder` SHALL take priority over the planner's
deterministic fallback order. Fetched `installsAfter`/`dependsOn` metadata,
dependency topological sorting, cycle handling, and generated-Dockerfile
feature layering SHALL remain reserved and MUST NOT be represented as
implemented behavior. A scalar string feature value SHALL map to the feature's
`version` option. Provision step IDs MUST be unique across the whole plan,
including collisions between positional suffixes and another feature's short
name; step labels SHALL retain the short name. A feature without a declared
`version` option may ignore the runner's exported `VERSION` value. A feature step SHALL fail when fetching or extraction
fails, or the fetched artifact lacks `install.sh`; remaining best-effort
provisioning steps SHALL continue.

#### Scenario: Explicit feature override order takes priority

- **WHEN** two enabled features are named in reverse order by
  `overrideFeatureInstallOrder`
- **THEN** their native install steps follow the override order

#### Scenario: Metadata dependency ordering is not promised

- **WHEN** a feature artifact's fetched metadata declares `installsAfter`
- **THEN** thegn makes no dependency-order guarantee beyond explicit override
  order and its deterministic fallback

#### Scenario: Failed feature installation does not stop provisioning

- **WHEN** a native feature fetch or extraction fails, or its artifact has no
  `install.sh`
- **THEN** that feature step is reported failed and later provisioning steps
  still run

### Requirement: Unsafe, reserved, editor-only, and unknown fields have distinct outcomes

thegn MUST refuse `privileged`, `capAdd`, `securityOpt`, `runArgs`, and `init`
without creating an approval path or passing them to the CLI provider. It SHALL
report recognized reserved repo fields, including `hostRequirements`, port
attributes, `waitFor`, `userEnvProbe`, `shutdownAction`, remote-UID settings,
`secrets`, `workspaceMount`, `overrideCommand`, compose override, and user
settings beyond feature-user seeding. It SHALL ignore editor-only
`customizations` and the descriptive metadata keys `name` and `$schema`
without warning, and those keys MUST NOT by themselves make a config
ineligible for the CLI provider. It SHALL report any other unknown top-level
key as unknown and reserved. This inventory SHALL describe the fields known to
this thegn version and MUST NOT promise automatic parity with the complete or
future containers.dev reference.

Image-label `devcontainer.metadata` inspection and merging SHALL remain
reserved. Because selection and doctor do not inspect images, thegn MUST NOT
claim to detect that label. The CLI provider MUST remain ineligible whenever
image or feature metadata may affect its effective inputs and that merged
configuration has not been checked. A refused native overlay request MUST
also keep the raw config on the native path.

#### Scenario: Privileged cannot be approved

- **WHEN** a devcontainer declares `privileged: true`, even alongside approved
  categories
- **THEN** privileged mode is not applied or passed to the CLI and the field is
  reported as refused for weakening isolation

#### Scenario: Unknown fields do not silently execute

- **WHEN** a selected file contains an unrecognized top-level field
- **THEN** the field is not applied and is reported as unknown and reserved

#### Scenario: Editor customization stays silent

- **WHEN** a selected file contains `customizations.vscode`
- **THEN** it is ignored without a warning

#### Scenario: Name and schema metadata stay silent

- **WHEN** a selected file contains only `name`, `$schema`, and `image`
- **THEN** no field is reported as unknown, reserved, or refused

#### Scenario: A name does not hide unchecked image metadata

- **WHEN** a named image config has no checked effective CLI configuration
- **THEN** status does not report the CLI provider as ready and launch retains
  the native OCI path

#### Scenario: A refused mount stays on the native path

- **WHEN** a named config requests a bind mount of a protected engine socket
- **THEN** the native overlay reports the refusal and the raw config is not
  passed to the CLI provider

### Requirement: Auto mode uses a safe CLI provider with native OCI fallback

`[sandbox] devcontainer` SHALL accept `auto` and `off`, defaulting to `auto`.
`off` MUST short-circuit before parsing or trust lookup. In `auto`, a local,
unprojected config MAY be CLI-ready only when its container source and all
requests are approved, it contains no refused/reserved/unknown field, refused
mount, or unchecked image/feature metadata, and the bounded provider version
probe succeeds. Because the current status and startup paths do not inspect
the CLI's merged configuration, configs with image or feature metadata remain
on the native path. Raw repo JSON MUST NOT reach the CLI when these safety
conditions fail. If the CLI is unavailable, degraded, ineligible, or fails to
start, thegn SHALL retain the native OCI fallback for the supported approved
subset.

#### Scenario: Off bypasses the repo file

- **WHEN** effective `[sandbox] devcontainer = "off"`
- **THEN** the file is not parsed or trust-queried and status is `off`

#### Scenario: Reserved content prevents raw CLI execution

- **WHEN** an otherwise approved config contains `hostRequirements`
- **THEN** the CLI provider does not receive the raw config and the native path
  may apply only the supported approved subset

#### Scenario: CLI startup failure degrades to the native path

- **WHEN** a CLI-ready provider fails during `devcontainer up`
- **THEN** thegn surfaces the failure and continues through the existing OCI
  fallback instead of executing on the host without isolation

#### Scenario: An established CLI session rejects changed configuration

- **WHEN** provider startup succeeded but the approved devcontainer file changes
  before a later pane enters that session
- **THEN** thegn blocks that pane command and requires preparation to run again;
  it MUST NOT execute the requested command directly on the host

### Requirement: Doctor and chrome expose the same transient state without a live build

For a repo context, `thegn doctor` SHALL report the `Devcontainer support`
block with mode, candidates, selected path or selection error, provider probe,
status, pending trust and field dispositions, and backend honorability. The
probe MUST NOT pull an image, build, start a container, execute lifecycle code,
or perform network I/O; it MAY run bounded `devcontainer --version`.

Off-loop hydration SHALL expose the same transient status in sidebar and
active tab-bar tokens as `dc:<selected-path> [<state>]`, or `dc:[<state>]`
without a selected path. Supported states SHALL be `off`, `ambiguous`,
`invalid`, `pending`, `ready`, and `degraded`; no status SHALL be persisted in
SQLite. `ready` SHALL mean CLI-ready, while `degraded` MAY still use the native
OCI fallback for the supported subset.

#### Scenario: Doctor does not build to answer status

- **WHEN** doctor examines a selected Dockerfile devcontainer
- **THEN** it reports selection, trust, provider, and backend state without
  building the Dockerfile or starting a container

#### Scenario: Pending status is consistent across surfaces

- **WHEN** a selected devcontainer has an unapproved category
- **THEN** doctor reports the pending request and chrome shows a `pending`
  devcontainer token derived from current approvals

## Findings

### Snapshot replacement can hand unapproved bytes to the CLI

**Severity:** high. During an established session, replacing the regular file at the snapshot path while leaving the approved original config unchanged passes containment checks; the digest still covers the original, while the CLI can read the replacement. Bind the provider read to the verified snapshot file identity and add a regular-file replacement regression.

### In-tree symlink references violate the reference policy

**Severity:** medium. An in-tree symlink used as a Dockerfile reference passes the resolver and Unix digest opener, although the requirement above refuses symlink components; the Compose resolver also accepts in-tree symlinks. Reconcile both resolvers with the shared path policy and add Dockerfile and Compose reference regressions.
