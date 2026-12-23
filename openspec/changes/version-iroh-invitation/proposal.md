# Version Iroh invitations and carry relay URLs

Phones need to redeem the same invitation data from QR codes and relay-only
peers need the configured relay URLs. Version the JSON invitation, accept the
existing unversioned files as v1, and add a compact QR text representation.

The shared format was introduced in `thegn-core` and has since moved to
`thegn-proto` under M-CORE-1, following decision D-10. `thegn-core` re-exports
it.

## Impact

This delivers programme M-REL-5 under THE-3135.
