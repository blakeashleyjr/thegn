# Provide the Android SDK through the mobile development shell

The mobile development shell composes a pinned Android SDK and NDK with
nixpkgs `androidenv`. It scopes Google's unfree licence acceptance to the
Android package names and exports SDK and NDK paths on supported hosts.

The platform contract covers Apple silicon Darwin and x86_64 Linux, with an
explicit evaluation scenario for aarch64 Linux, where Google does not provide
an NDK host build.

## Owners

- THE-3128 — Cross-Platform Support & Verification
