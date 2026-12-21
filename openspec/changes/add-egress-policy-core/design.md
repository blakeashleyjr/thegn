# Design

The policy core is a pure decision contract. Resolution and classification
produce the inputs; this change does not prescribe an implementation for the
host-pattern module. D1 places the later proxy in a separate
`thegn-egress` process, with the policy vocabulary shared through
`EgressKind { Enforce, Translate, PortPinned, Offline, Unmanaged }` (B11).

## Decision order

Policy evaluation applies these checks in order:

1. Malformed hostnames and cloud metadata names are hard-denied.
2. Matching deny rules take precedence.
3. Matching allow rules are considered next.
4. An IP literal is allowed only by `allow_ip` or an exact `local` rule.
5. If no rule decides and approvals are enabled, ask; otherwise deny.

After name resolution, every returned address is checked. RFC1918, loopback,
link-local, CGNAT, and the host's own interface addresses are denied by default.
Exact `local` rules or `guard_allow` classes may waive RFC1918, loopback,
CGNAT, and host-interface denials. Link-local addresses cannot be waived,
consistent with B16. Cloud metadata addresses remain denied in every case.

## Presets and network modes

Presets are immutable, versioned data. `agent@1` permits agent groups only;
`development@1` is the development preset; and `unrestricted@1` allows `*`
through the proxy, so destination guards and auditing still apply. An `@N`
reference stays bound to that version. Widening a preset requires a
user-owned grant.

B14 is fail-closed: while no datapath exists, `network = "allowlist"` resolves
to `none` and records that egress was requested. It never selects `nat` or
`host`. The direct route is named `direct` and is limited to interactive panes.

## Repo overlay clamp

The repo overlay is the least-trusted policy layer. Floors may only tighten,
ceilings intersect, accumulated restrictions only add, and forbidden keys are
dropped with a clamp event (or rejected by strict validation). Egress-owned
tables are absent from the repo representation; the trusted owner config is
the sole egress schema (B15).
