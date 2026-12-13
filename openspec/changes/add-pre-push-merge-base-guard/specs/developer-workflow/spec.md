## ADDED Requirements

### Requirement: Pre-push refuses unrelated history

The pre-push gate SHALL refuse each pushed branch ref whose commit has no merge
base with `origin/main`. It SHALL name every refused ref and explain how to set
`THEGN_ALLOW_UNRELATED_PUSH=1` for a deliberate push. If `origin/main` is
unavailable, the gate SHALL refuse branch updates unless the named override is
set. Tags and branch deletions SHALL be unaffected by the baseline check.
Entering the development shell MUST NOT write to `.git/hooks`.

#### Scenario: An orphan-history branch is refused

- **WHEN** a branch with no shared commit history is pushed while `origin/main` is available
- **THEN** the hook refuses it, names the ref and prints the override variable

#### Scenario: A branch descended from main is allowed

- **WHEN** a branch with a merge base with `origin/main` is pushed
- **THEN** the hook allows it

#### Scenario: Tags and branch deletions are unaffected

- **WHEN** a tag is pushed or a branch is deleted
- **THEN** the hook allows the update without a merge-base refusal

#### Scenario: The comparison baseline is missing

- **WHEN** a branch is pushed without a resolvable `origin/main`
- **THEN** the hook refuses it and names the override

#### Scenario: An explicit override permits unrelated history

- **WHEN** `THEGN_ALLOW_UNRELATED_PUSH=1` is set for a push
- **THEN** the hook allows unrelated branch history

#### Scenario: Development shell entry leaves hook files alone

- **WHEN** a developer enters the Nix development shell
- **THEN** no file in the repository's `.git/hooks` directory is written or replaced
