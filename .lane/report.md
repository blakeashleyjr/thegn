Verdict: done

Security hunt over `crates/thegn-svc/src/issue/jira.rs` (base `origin/tg/lanes-base`). No vulnerability
could be confirmed in the file, so no code was changed and no test was added. One scope gap is reported
below for a design decision.

## Fixed

None. Nothing in the area could be proven exploitable by reading the code.

## Findings

### Jira project pin limits listing only: search and by-key operations reach every project the token can see

- Severity: low
- Location: `crates/thegn-svc/src/issue/jira.rs:1127` (`search`), `:707` (`get_issue`), `:897` (`update_issue`);
  the pin is applied only at `:674` (`list_issues`) and `:798` (`create_issue`).
- How it goes wrong: with `[issues.jira] project_key = "PROJ"` configured, `list_issues` adds
  `project = "PROJ"` to the JQL, but `search` sends `text ~ "<query>" ORDER BY updated DESC` with no project
  clause, so `thegn issue search foo` (and the control-API search verb) returns issues from every project the
  API token can read. Likewise `get_issue("jira:OTHER-5")` and `update_issue("jira:OTHER-5", …)` only check
  that the key is well formed, so a control-API caller holding issue write scope can retitle or transition an
  issue outside the pinned project. No router-level check exists either (`rg project_key
  crates/thegn-svc/src/issue/mod.rs` shows only the constructor call). `docs/help/configuration.md` describes
  a pinned Jira project as a "ceiling", which a reader will take to bound all operations. Linear's `search`
  is likewise not team-scoped, so this may be intended; it needs a decision rather than a silent fix.
- Suggested fix: when `project_key` is set, AND `project_filter_jql(project_key)` into the search JQL, and in
  `get_issue`/`update_issue` reject a `PROJECT-n` key whose project differs from the pin (numeric ids would
  need the fetched key checked before any mutation). Otherwise, document that the pin scopes listing and
  creation only.

## Checked

Read all of `jira.rs` with `identity.rs`, the request/response path of `http.rs`, `backend_from_account` and
`validate_issue_id`/`validate_issue_identity` in `mod.rs`, the Jira requirement in
`openspec/specs/provider-seams/spec.md`, `docs/help/configuration.md`, and the CLI display path
(`cmd/issue.rs`, `cmd/issue_tracker.rs`), and found sound: issue and project keys are grammar-checked
(`jira_key`/`jira_project`) before reaching a URL path or JQL, including keys echoed back by the server;
path suffixes are an allowlist; JQL text is Lucene- then JQL-escaped (the escaped set matches Jira's
documented reserved characters, and a backslash can never survive to form `\u` or close the literal) and
then percent-encoded, as is the server-supplied `nextPageToken`; requests cannot leave the configured origin
and redirects are refused, so credentials are not forwarded; error values carry only the status code, never
response bodies or the Authorization value; browse URLs are built from the configured origin, not the
response `self` link; every pagination loop is capped at 20 pages with saturating offsets and the shared
byte/deadline budget; ADF recursion is bounded by serde_json's depth limit; Basic/Bearer selection matches
the spec; tracker-supplied text is stripped of terminal controls at the CLI boundary (`terminal_field`,
`safe`). Deliberate and left alone: plain `http://` origins are admitted for self-hosted instances, and
response identity is syntax-checked only (account binding is tracked as THE-324).
