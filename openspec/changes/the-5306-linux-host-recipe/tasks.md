## Implementation

- [x] Add the systemd unit and the recipe document.
- [x] Link the recipe from the server contract and the AWS recipe.
- [x] Accept ACL-granted systemd credentials (mode 0440) as the seal key source.

## Verification

- [x] Parse the unit in `packaging/tests` and run `systemd-analyze verify` where available.
- [ ] On a systemd host, follow the recipe and confirm that the server starts, restarts after a kill, and unseals with the encrypted credential.
