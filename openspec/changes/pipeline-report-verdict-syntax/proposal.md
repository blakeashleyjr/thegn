## Why

Dispatch reports accept several first-line verdict spellings. The parser's
accepted forms need a contract so stored report verdicts stay predictable in
verification and roster views.

## What Changes

- Specify the recognized first-line verdict tokens and optional label syntax.
- Require a colon or dash after the optional `verdict` label, including when
  Markdown emphasis surrounds the label.
- Keep prose such as `Verdict passed to the Lead for review` unclassified.

Out of scope: changing report storage, gate evidence, or unattended landing
policy.
