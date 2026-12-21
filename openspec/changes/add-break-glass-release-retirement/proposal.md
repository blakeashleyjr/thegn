# Add an audited break-glass release retirement path

Ordinary release creation and retry must never remove or demote a published
release. Operators still need a separately authorized way to retract a release
when its contents must be withdrawn. Add a workflow that runs only from the
protected main branch, requires approval through a dedicated GitHub environment,
requires exact tag-specific typed confirmation, and refuses draft releases.
Retraction removes the GitHub Release and its assets while retaining the tag.

This change adds a durable intent and outcome ledger for Homebrew/AUR
publication. It does not automatically roll forward a target after a partial
publication; the ledger preserves the approved tips and observed outcomes for
an independently dispatched recovery workflow.
