# process-supervision Specification

## Purpose

Define bounded ownership for long-lived local subprocess trees and their standard pipes.

## Requirements

### Requirement: Long-lived children have generation-bound tree ownership

The process crate SHALL provide an API that returns requested owned standard
pipes together with an owner bound to the process group created by that spawn.
Stopping one owner SHALL affect only that generation. A backend without verified
process-tree containment SHALL return an explicit unsupported error without
spawning the child.

#### Scenario: A caller takes ownership of live pipes

- **WHEN** a child is spawned with stdin, stdout or stderr requested
- **THEN** each requested pipe is returned as an owned handle while the owner
  retains authority over that spawn's process group

#### Scenario: A backend cannot verify containment

- **WHEN** the owner API is called on a backend without verified tree
  containment
- **THEN** it returns an unsupported error and does not start the command

### Requirement: Tree teardown is bounded and reports verification

Stopping a tree owner SHALL use separate bounded graceful-stop, forced-stop
and leader-reap phases. A leader that exits before its descendants SHALL NOT
release ownership of the remaining process group. The result SHALL distinguish
a drained group, a terminated group and a group whose quiescence could not be
verified.

#### Scenario: The leader exits while a descendant holds a pipe

- **WHEN** the owner is stopped after its leader exits but a descendant remains
- **THEN** the descendant is signalled through the same spawn generation and
  the result is not reported as drained until group emptiness is verified

#### Scenario: A process outlives the forced-stop deadline

- **WHEN** the process group remains observable after the forced-stop budget
- **THEN** the owner returns an unverified outcome within its bounded teardown
  phases
