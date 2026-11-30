# Fix provider seeding from shallow clones

Provider sandbox provisioning currently bundles the local branch without its
shallow boundary. A bundle made from a depth-limited clone therefore points to
parents that are absent locally and cannot be cloned by the sandbox.

Seed shallow source repositories as a Git pack plus the source shallow-boundary
file. If seeding fails after provisioning created a sandbox, destroy that
sandbox so a failed launch does not leave a billable instance running.
