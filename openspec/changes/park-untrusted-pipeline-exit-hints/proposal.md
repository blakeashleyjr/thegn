# Park pipeline exits without trusted evidence

Ignore terminal screen text when deciding whether a failed pipeline worker may be relaunched. Without a typed exit category bound to the worker session and run generation, park the exact row for human review without spending retry budget.

## Scope

This change removes screen-text retry authority. Authenticated typed provider/harness categories, complete durable retry metadata, and consistent reporting surfaces remain follow-up work.
