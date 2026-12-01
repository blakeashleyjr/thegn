- [x] Accept an absent private `refs/` while requiring shared refs coverage.
- [x] Re-arm coverage when private refs appear, including during registration.
- [x] Prove nested private ref writes advance the replacement generation.
- [ ] On ARM Linux, run
      `every_writer_advances_the_generation_in_a_linked_worktree` and
      `absent_private_refs_rearms_before_nested_refs_are_claimed`.
- [ ] On Darwin, run the same two focused tests and record the native host
      result.
