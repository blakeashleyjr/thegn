# Bind chunk dependencies to path identities

Chunk `after:` resolution uses canonical repository-relative chunk paths as
identities. The existing basename form remains a compatibility alias only when
it names one distinct path in the current same-stage candidate set. Multiple
paths with the same basename remain ambiguous, and a chunk cannot depend on
itself through either spelling. Repeated attempts at one path are governed by
the newest row; `Done`, `Merged`, and `Landed` are successful states.

Worker-authored `overlaps:` values remain descriptive only and do not waive
collision checks. Verification for this lane is static only: compilation,
focused tests, and clippy were prohibited by the lane instructions. The new
resolver regression has been added but not run.

This is a partial THE-504 implementation. It does not yet persist immutable
chunk/run identities, bind the DAG to config or manifest generations, provide
pair-bound overlap approvals, revalidate resume claims, or expose provenance
through every public surface. Those paths remain open work before THE-504 can
meet its full acceptance criteria.
