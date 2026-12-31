# Proposal — THE-5440 show and retry a failed copy of local changes

A failed copy of local commits and edits into a new sandbox stays non-fatal,
but it is no longer forgotten after one warning. `thegn env status` and the
Environments panel show "local changes were not copied" until a copy succeeds,
and the next open of the provisioned sandbox retries the copy once when nobody
has touched its checkout.

The failed run saves the sandbox's commit and branch next to the outcome it
already recorded. The retry is allowed only while the checkout is clean and
still there. That condition is checked before anything is uploaded and again in
the same remote command that applies the copy. The retry measures commits from
the sandbox's own `HEAD`, because the host may have committed or pushed since.

Owner: THE-5440.
