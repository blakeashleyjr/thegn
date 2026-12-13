# terminal-search Specification

## ADDED Requirements

### Requirement: One wedged session cannot hang a history search

`sessions.search` SHALL bound the wait for each live session's history with a short per-session
deadline, asking all sessions concurrently. A session that misses its deadline SHALL be skipped,
the reply SHALL report `truncated: true`, and the sessions that did answer SHALL still be searched.

#### Scenario: A session actor does not answer

- **WHEN** one live session's actor accepts the history request but never replies
- **THEN** the search returns within the deadline with the other sessions' hits and
  `truncated: true`
