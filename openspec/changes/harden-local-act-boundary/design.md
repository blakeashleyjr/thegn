# Design

`test/act_guard.py` is the admission point for `just act` and `just act-job`.
It appends the OS null device as act's secret file on every run, so the
runner's implicit `.secrets` lookup cannot expose a persistent file. The only
admitted credential is a non-empty `NIX_GITHUB_TOKEN` passed through `--secret`
on that invocation. File-based or actrc credentials are refused. Env files and
injection of the host token through `--env` are refused as alternate paths.

Every effective runner image mapping must exactly match a digest-pinned mapping
in the checked-in `.actrc`. `--reuse`, `--action-cache-path`, and
`--action-offline-mode` are refused for anonymous and credentialed runs. All
accepted executions add `--rm`.

The clean-HEAD credential check still does not establish that HEAD is an
approved revision. The container engine remains a local host trust boundary.
