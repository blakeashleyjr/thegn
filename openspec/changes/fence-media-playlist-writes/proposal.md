# Fence media playlist writes

Linear: THE-497

## Impact

Playlist activation uses a generation and player lease captured when the picker
was populated. The live playlist capability and generation must still be valid
after preflight, at the provider's mutation boundary.
