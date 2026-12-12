# Native GUI worker refill preflight

Run `python3 scripts/native_gui_refill.py --dispatch-snapshot dispatches.json
--issue linear:THE-123` against a complete saved `thegn dispatch list --limit
4096 --json` roster. Preserve the exact `issue_id` value from the rows (for
example, `linear:THE-123`); concatenate every page into one JSON array, fetching
older pages with `--before <last-row-id>` until a page is empty. The output
reports every nonterminal row for that issue. `clear`
means only that dependency receipt checks may proceed; it does not admit or
launch a worker. Missing and unfamiliar liveness stay blocked as
`unknown_open_state`.

This preflight is a small part of THE-2537. The persistent target-30
supervisor, atomic dispatch and restart recovery, exact predecessor receipt
admission, Sol review pairing, the Mac build host build/runtime evidence, integrated
parity acceptance, and native and guest gates still need to be wired together
and verified before refill can stop.
