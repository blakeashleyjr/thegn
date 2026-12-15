# Contain managed npm and Cargo installers

Managed npm and Cargo package code must not inherit host credentials or
unrestricted filesystem access. This change tightens the installer boundary,
redacts bounded output safely, and protects publication of acquired tools.

The authenticated registry broker remains open. Until it can enforce the
declared registry and artifact-origin policy, contained acquisition stays
offline-only.
