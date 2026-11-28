# Design — truthful usage account states

Keep `UsageReason` in the substrate-free core snapshot, with `note` retained
for compatibility. Service gathering classifies local credentials and HTTP
results at the I/O seam. The pure shared usage view owns human-readable
reason and identity labels. Credential contents never enter logs.
