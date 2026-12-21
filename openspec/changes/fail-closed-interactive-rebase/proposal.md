# Make interactive rebase edits generation-safe

Linear: THE-373

Interactive rebase planning and sequencer editing must preserve the exact
history and todo state that the user approved. Required Git observations must
fail closed, the plan must remain bound to one repository generation, and Git
must consume the exact prepared todo bytes. Live todo edits must preserve
unrecognized content or refuse the edit. Uncertain sequencer state must remain
unknown and include manual recovery guidance.

This change builds on the typed bounded Git outcomes from THE-368 and the
cross-process mutation transaction from THE-372. It completes the interactive
rebase path in small slices; it does not broaden the generic remote Git API or
automatically continue or abort a rebase.
