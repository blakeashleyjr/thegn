## ADDED Requirements

### Requirement: Dispatch reports expose a leading verdict consistently

Stored dispatch reports SHALL derive their verdict from the first non-empty
line's leading token. The optional `verdict` label SHALL be followed, with
optional whitespace and Markdown emphasis, by a colon or dash. Markdown
emphasis around the verdict token SHALL also be ignored. The
recognized verdict tokens SHALL be `pass`, `passed`, `approved`, `done`,
`complete`, `revise`, `fail`, `failed` and `blocked`, case-insensitively. Plain
prose beginning `Verdict passed ...` SHALL NOT be treated as a labeled verdict.
`dispatch verify` and `dispatch list` SHALL use this parsed verdict for stored
reports.

#### Scenario: A Markdown or dashed PASS is parsed

- **WHEN** a report begins with `PASSED`, `**PASS**`, `Verdict - PASS` or
  `**Verdict:** PASS`
- **THEN** its verdict is `pass`

#### Scenario: Verdict prose is not a verdict label

- **WHEN** a report begins with `Verdict passed to the Lead for review`
- **THEN** its verdict is `none`
