# Add an audited break-glass release retirement path

Ordinary release creation and retry must never remove or demote a published
release. Operators still need a separately authorized way to retract a release
when its contents must be withdrawn. Add a workflow that runs only from the
protected main branch, requires approval through a dedicated GitHub environment,
requires exact tag-specific typed confirmation, and refuses draft releases.
Retraction removes the GitHub Release and its assets while retaining the tag.

This change does not add automatic recovery for Homebrew/AUR divergence. The
existing publication saga remains evidence for manual reconciliation.
