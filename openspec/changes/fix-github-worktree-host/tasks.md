- [x] Derive the expected GitHub host from the anchored worktree's remote when
      no repository or `GH_HOST` names one.
- [x] Apply the update title check to `create_issue` before spawning `gh`.
- [x] Fake-`gh` regression for an enterprise worktree (HTTPS and scp-style
      remotes) across list, search and get; unit tests for remote parsing and
      priority; create-title regression.
- [x] Resolve worktree remotes through `git remote -v`, retain `gh` host
      filtering, and cover an earlier unauthenticated GitLab remote plus a
      rewritten GitHub Enterprise origin.
- [x] Specify and cover iroh pre-auth admission limits and replacement
      connection closure on re-registration.
