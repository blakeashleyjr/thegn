# AI Gateway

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

### Requirement: Skill selection is deterministic and scope-aware

Selection SHALL be a pure decision over bounded task context, the resolved
global/workspace/worktree scope, installed package pins, and policy. It MUST
match only declared selectors, MUST NOT infer context through a model call, and
MUST return the same ordered result for equal inputs. Stable order SHALL use
package name, version, and digest. Selection MUST NOT fetch or mutate packages.

#### Scenario: Equivalent selection inputs produce stable ordering

- **WHEN** selection runs repeatedly with the same context, scope, pins, and
  policy
- **THEN** it returns the same eligible packages in the same stable order

#### Scenario: Scope and policy exclude a package

- **WHEN** a pinned package does not match the resolved scope or is disabled by
  policy
- **THEN** it is omitted without changing its pin or cache entry

### Requirement: Managed skill delivery is opt-in at one accepted boundary

Remote package delivery SHALL default off and SHALL use the single
harness/proxy request or injection boundary accepted before implementation.
The current `Harness::skill_layout()` native project directory is the existing
harness-facing file seam; it MUST NOT be described as model-request
interception. The model proxy MUST NOT transform requests to inject skills
unless a separate accepted proxy contract explicitly adds that transform. This
change MUST NOT add a second model-request interception path. Existing embedded
skills remain a separate shipped source.

#### Scenario: Disabled or passthrough delivery is inert

- **WHEN** remote managed delivery is disabled, AI is unavailable, or the
  accepted request path is in passthrough mode
- **THEN** no remote skill content is delivered, no package is fetched or
  installed, and the model request is unchanged

#### Scenario: Managed delivery uses only the accepted seam

- **WHEN** remote managed delivery is enabled for an eligible installed skill
- **THEN** content is surfaced through the one accepted harness/proxy boundary
  and no alternate launcher, ACP, MCP, or registry interception path is used
