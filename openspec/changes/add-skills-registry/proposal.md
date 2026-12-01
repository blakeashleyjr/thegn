# Add a versioned, proxy-backed skills registry

> **Status: design rewrite; implementation blocked on the model-proxy request
> contract and the harness injection contract.** The former ACP/termite design
> is obsolete. This change must not add a second model-request interception path.

## Summary

Extend the existing skills registry with an optional remote catalog and
explicit package installation. A package is identified by a validated name,
semantic version, metadata, and content digest. Installation pins one exact
version and digest. Package content enters the local cache only through an
explicit install or upgrade; selection never downloads or installs content.

The existing shipped embedded skills remain a separate source and keep their
current worktree-seeding lifecycle. Remote skills are not shipped skills and do
not alter the embedded registry.

Selection is a pure, deterministic decision over the task context, the
global/workspace/worktree scope, and managed-injection policy. Stable ordering
uses package name, version, and digest. Skill bodies remain inert prose: neither
the registry nor the proxy evaluates or executes package code.

## Current architecture and boundary

The host resolves an agent through `thegn_core::harness::Harness`. Its
`skill_layout()` describes a harness-native project skill directory; the host
filesystem adapter validates and seeds files there. This is the current
harness-facing delivery seam. Managed delivery for the remote registry must be
separately opted into and must not change the existing embedded-skill defaults.

The model proxy is an opt-in HTTP router and relay. It does not transform model
requests to inject skills; its OpenAI response stream is explicitly relayed
without transformation. ACP/bouncer/tool interception is out of scope.
The current model request boundary is `thegn-proxy::server::chat_completions`
and `anthropic_messages`; neither is a managed-skill injection seam today. The
current harness delivery boundary is `Harness::skill_layout()` followed by the
host filesystem seeder. Any future model-request injection requires an accepted
proxy request contract and harness contract first, and must be implemented at
that single named boundary. Do not add request rewriting to the registry, host
launch path, or a parallel proxy/middleware.

With managed injection disabled, AI disabled, or the model request in
passthrough mode, registry selection contributes no content and causes no
network request, install, cache write, or model-request mutation.

## Scope

- Define versioned remote package metadata, validation, explicit installation,
  exact version/digest pins, and cache behavior.
- Define deterministic selection over context, scope, policy, and stable order.
- Define opt-in managed delivery at the accepted harness/proxy boundary.
- Keep skills declarative prose. Reject executable package payloads and do not
  provide lifecycle hooks, tools, MCP references, or code evaluation.
- Preserve the independently shipped embedded registry.

## Follow-ups before implementation

1. Accept a harness contract that names how managed skill content is surfaced
   to each supported native agent and how user files remain authoritative.
2. Accept a model-proxy request contract only if request-time transformation is
   required; establish ownership, enabled/passthrough behavior, and bounded
   inputs there. Do not infer interception from the proxy's routing role.
3. Choose the remote catalog transport and trust policy, including digest and
   signature requirements, then specify their validation tests.
4. Reconcile the accepted OpenSpec base spec, public docs, root task ledger, and
   Linear status; archive this change only after implementation and verification.
