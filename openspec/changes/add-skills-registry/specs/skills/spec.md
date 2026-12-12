# Skills

## ADDED Requirements

### Requirement: Remote skill packages are versioned and explicitly installed

The remote skills registry SHALL validate package names, semantic versions,
bounded metadata, and content digests before accepting a package. An install
SHALL pin an exact `(name, version, digest)`. Package content MUST enter the
local cache only after an explicit install or upgrade. Listing, selection, and
agent launch MUST NOT implicitly install, upgrade, or cache package content.
Only installed and pinned packages are eligible for selection. Installed skill
content is declarative prose; the registry MUST NOT evaluate or execute
package-provided code.

#### Scenario: Uninstalled catalog package is not cached or selected

- **WHEN** a package appears in a catalog but has not been explicitly installed
- **THEN** its content is not written to the local cache and it is not eligible
  for selection

#### Scenario: Install pins exact content

- **WHEN** an operator explicitly installs a valid package version
- **THEN** the registry records its exact version and digest, caches that
  content, and later resolves the same pin without silently floating to a newer
  version

#### Scenario: Invalid package metadata is rejected

- **WHEN** package metadata has an invalid name or semver, exceeds a declared
  bound, or its content digest does not match
- **THEN** installation fails without creating a pin or cached content

### Requirement: Skill selection resolves scope before applying policy

Selection SHALL be a pure decision over bounded task context, global, workspace,
and worktree settings, installed package pins, and policy. For enablement and
the complete `(name, version, digest)` pin independently, an explicit
worktree value SHALL override workspace and global values, an explicit
workspace value SHALL override global, and an omitted value SHALL inherit from
the next broader scope. Pins SHALL resolve atomically and SHALL NOT combine
fields or fall back to an inherited pin if the narrower pin is unavailable. If
no scope enables a package, enablement defaults off; a package without a
resolved installed pin is ineligible. Mandatory policy denials SHALL be
applied after scope resolution and SHALL override enablement and pins at every
scope. Policy allowances alone SHALL NOT enable a package. Selection MUST
match only declared selectors, MUST NOT infer context through a model call,
and MUST return the same ordered result for equal inputs. Stable order SHALL
use package name, version, and digest. Selection MUST NOT fetch or mutate
packages.

#### Scenario: Equivalent selection inputs produce stable ordering

- **WHEN** selection runs repeatedly with the same context, scope settings,
  pins, and policy
- **THEN** it returns the same eligible packages in the same stable order

#### Scenario: Inherited enablement is overridden by a worktree rule

- **WHEN** a package is enabled globally and a worktree explicitly disables it
- **THEN** the worktree value wins, and the package is omitted without changing
  its pin or cache entry

#### Scenario: Worktree pin replaces an inherited pin

- **WHEN** a package has a global pin and the worktree explicitly pins another
  installed version of that package
- **THEN** selection uses the worktree's complete pin and does not combine it
  with or fall back to the global pin

#### Scenario: Policy denial overrides resolved settings

- **WHEN** a package is enabled and pinned at any scope but mandatory policy
  denies it
- **THEN** it is omitted without changing its pin or cache entry

### Requirement: Managed skill delivery is opt-in at one accepted boundary

Remote package delivery SHALL default off and SHALL use only the single
harness/proxy request or injection boundary accepted before implementation.
The current `Harness::skill_layout()` native project directory is the existing
harness-facing file seam; it MUST NOT be described as model-request
interception. This change does not grant permission to mutate model requests;
any future request mutation requires the separately accepted `model-proxy`
contract. This change MUST NOT add a second model-request interception path.
Existing embedded skills remain a separate shipped source.

#### Scenario: Disabled or passthrough delivery removes prior managed content

- **WHEN** remote managed delivery is disabled, AI is unavailable, or the
  accepted request path is in passthrough mode, including after a prior session
  delivered a remote skill
- **THEN** no remote skill content remains discoverable in native skill paths
  before launch, no package is fetched, installed, or written to cache, and
  proxy forwarding is equivalent to the same route's normal forwarding with
  registry delivery off

#### Scenario: Native delivery accounts for local edits

- **WHEN** the accepted harness contract permits native skill files and a
  previously managed remote skill has local edits when delivery is opted out
- **THEN** the managed content is removed from native discovery paths before
  launch, and any content preserved for the user is kept outside those paths
  until delivery is explicitly enabled again

#### Scenario: Managed delivery uses only the accepted seam

- **WHEN** remote managed delivery is enabled for an eligible installed skill
- **THEN** content is surfaced through the one accepted harness/proxy boundary
  and no alternate launcher, ACP, MCP, or registry interception path is used
