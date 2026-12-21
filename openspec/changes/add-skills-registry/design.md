# Design

## Existing seams

The existing local registry is split by responsibility:

- `thegn_core::skills` parses bounded prose documents and makes pure seed
  decisions.
- `thegn_core::harness::Harness::skill_layout()` declares each native project
  skill directory.
- `thegn-host` discovers configured local packages and performs filesystem
  seeding through its host adapter.
- `thegn-proxy` routes and relays model traffic. It does not inject skills;
  its OpenAI response stream is relayed without transformation, and
  ACP/bouncer/tool interception remains explicitly absent.

The current model request handlers are `thegn-proxy::server::chat_completions`
and `anthropic_messages`; neither injects skills. The current harness delivery
boundary is `Harness::skill_layout()` followed by the host filesystem seeder.
The registry must extend the local registry and host adapter without treating
the proxy as an automatic interception point. Any future request/injection
boundary must be accepted in the harness and proxy contracts before code adds
managed delivery. Native file delivery does not imply a universal runtime
request hook.

## Package and pin model

A remote catalog entry has a path-safe package name, a valid semantic version,
bounded metadata, and a content digest. Metadata is declarative and includes
description and deterministic context selectors. Package content is an inert
`SKILL.md`-style document subject to the existing size, UTF-8, path, and
frontmatter validation. Unknown metadata fields are rejected. Package content
remains inert prose; the registry never evaluates or executes code described or
included in a skill.

Catalog discovery does not install content. Only an explicit install or
upgrade may fetch a package body and write it to the local cache. The install
record pins `(name, version, digest)`; later resolution reads that exact
content and never silently floats to a newer version. Selection never fetches,
installs, upgrades, or refreshes cache state. Uninstalled catalog entries are
not eligible for selection. Uninstall removes the pin and cached body according
to the retention policy to be defined with the store design.

The remote package store/cache is separate from the embedded manifest and its
shipping version markers. Remote installs do not change, override, or remove
embedded skills.

## Deterministic selection

Selection is a pure core operation over an explicit context value, global,
workspace, and worktree settings, installed package pins, and policy. Resolve
each setting independently from broadest to narrowest scope: an explicit
workspace value overrides the global value, and an explicit worktree value
overrides both. An omitted value inherits from the next broader scope. This
applies to enablement and to the complete `(name, version, digest)` pin; a
narrower explicit pin replaces the inherited pin atomically rather than
combining fields or falling back when that pin is unavailable. If no scope
provides a value, enablement defaults off and the package is ineligible without
a pin. After resolving settings and the effective pin, mandatory policy
denials take precedence over all scope settings and cannot be overridden by an
enablement or pin at a narrower scope. Policy allowances do not enable a
package by themselves. A package is eligible only when it is installed at its
resolved exact pin, enabled at its resolved scope, allowed by policy, and its
declared selectors match the supplied context. Results sort by
`(name, semver, digest)` after resolution and have no filesystem, network,
database, clock, randomness, or model dependency.

Context is supplied by the caller as bounded structured facts. The registry
does not ask a model to classify a task and does not scan arbitrary prompt or
conversation history. Matching rules must be explicit and covered by pure core
tests before they are implemented.

## Managed delivery policy

Managed delivery is opt-in, with an explicit default-off setting for remote
packages, separate from the existing `[skills].enabled` behavior for embedded
and configured local skills. When disabled, when AI is unavailable, or when the
request/harness is in passthrough mode, selection produces no injected content
and has no network, cache, or model-request side effects.

When enabled, delivery must use the single boundary accepted by the harness
and proxy contracts. If that contract permits native skill files, it must also
define lifecycle reconciliation: before a launch with delivery opted out, AI
disabled, or passthrough active, previously registry-managed remote content
must be removed from every native discovery path. If local edits need to be
preserved, retain them outside those discovery paths until delivery is
explicitly enabled again. Returning no newly selected content is insufficient
because a prior session may have left files discoverable. A future request-time
transform may only be added inside the accepted proxy request path. No second
interceptor may be introduced in a launcher, ACP adapter, MCP path, or registry
helper. No skill code is loaded, evaluated, or executed.

## Persistence and transport decisions still open

The base spec must settle catalog transport, source allowlisting, response and
package size limits, digest/signature trust, cache retention, and schema
migration. These choices affect trust and persistence and are intentionally not
guessed in this blocked rewrite. Store only an explicitly installed package
body and its exact pin; ephemeral catalog metadata may be used for a listing
operation but must not be treated as installed content.

## Verification shape

The implementation follow-up should test metadata rejection and size bounds,
explicit-install-only cache writes, exact pin resolution, deterministic
selection across context/scope/policy, disabled and passthrough no-op behavior,
stale managed-content removal before launch, and refusal to execute package
content. Proxy tests must compare forwarding with registry delivery disabled to
the same route's normal forwarding baseline; they must not require raw
client-to-upstream byte equality when the existing route translates protocols.
Tests must also prove that no second interception path exists.
