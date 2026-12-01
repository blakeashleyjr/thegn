# Design

The policy lives in `thegn_core::lifecycle`, alongside other pure lifecycle
decisions. `StockSessionParkCandidate` carries already-observed facts and
`stock_session_park_blockers` returns every failed gate in stable order. It does
not perform I/O or infer idleness from a process signal. Adapters must collect
the facts from the pinned harness, close input admission, recheck volatile
conditions, and retire the process only after checkpoint verification.

This boundary keeps shared-host and VM ownership out of the core policy. A
future adapter must separately establish single ownership, safe transport
reinitialization and delivery reconciliation before advertising park/wake.
