## ADDED Requirements

### Requirement: Browser file grants remain separate from paired control credentials

Browser file preview MAY use a paired bearer with `read` scope at the exact
trusted viewer origin to mint a one-time bootstrap ticket, then exchange it
for a separate random file grant. Mint and exchange SHALL perform the existing
approval, expiry, revocation, device-policy, scope, admitted-worktree and Lead
confinement checks. The ticket and grant SHALL bind to their authorizing
pairing/device, admitted worktree and stable document session. Local minting
SHALL honor the existing `local_admin = false` policy. The grant is limited to
one worktree-bound document revision and its explicitly derived supported
assets; it is not a control-plane bearer and MUST NOT be accepted by any
control API operation. Pairing revocation or expiry SHALL immediately deny
reads and tear down its event stream within five seconds. The control bearer
MUST NOT be copied into a browser URL, cookie, HTML document, event or
sandboxed frame. Preview routes SHALL require the exact configured `Origin`
without adding a CORS origin or relaxing the existing allowlist for ordinary
paired clients. `preview.fetch` remains an `exec`-scoped diagnostic operation
and is not the browser file transport.

#### Scenario: An authorized read-scoped paired browser opens one file

- **WHEN** an authenticated viewer with `read` scope requests a file preview
- **THEN** the trusted origin mints a short-lived file grant for that exact
  pairing, admitted worktree, path and revision after all normal pairing and
  confinement checks pass, and the paired bearer is never exposed to the file
  document

#### Scenario: Scope or confinement denies grant minting

- **WHEN** a pairing lacks `read`, is pending approval, expired, device-bound
  against this request, or Lead-confined away from the target worktree
- **THEN** no ticket or grant is minted and the denial follows ordinary paired
  authorization behavior

#### Scenario: Pairing is revoked or expires while preview is open

- **WHEN** the authorizing pairing is revoked or expires with a grant or event
  stream active
- **THEN** reads are denied immediately and the preview stream is torn down
  within five seconds

#### Scenario: Bootstrap ticket is invalid or reused

- **WHEN** a ticket is malformed, expired, from another origin/worktree, or
  has already been exchanged
- **THEN** exchange fails closed and creates no grant

#### Scenario: A file grant is presented to a control API route

- **WHEN** a browser file grant is sent to a control API operation
- **THEN** authentication rejects it because it is not a paired control bearer

#### Scenario: An unlisted origin requests cross-origin access

- **WHEN** the untrusted document or app origin requests a control API route
- **THEN** the response grants no CORS access and the trusted viewer continues
  to perform authorized file reads on its exact origin
