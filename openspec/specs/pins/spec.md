# Pins

## Purpose

Pinned programs are daemon panes that live independently of tabs and visibility —
a top strip and tabbar chips host long-running helpers (proxy, monitors, scratch
shells). A supervisor owns their lifecycle, restarts them per policy on exit, and
resurrects them across restarts.

## Requirements

### Requirement: A supervisor owns daemon panes across tab and workspace switches

A `PinSupervisor` SHALL own pinned program panes independently of the active tab or workspace, MUST keep them alive across tab/workspace switches, and MUST resurrect them from persisted pin state on restart.

#### Scenario: Pin survives a workspace switch

- **WHEN** the user switches workspaces
- **THEN** running pins keep running, owned by the supervisor

#### Scenario: Pins resurrect on restart

- **WHEN** thegn restarts
- **THEN** previously running pins are resurrected from persisted pin state

### Requirement: Launch-or-focus with restart-on-exit policy

A pin keybind SHALL launch the pin if not running or focus it if running, and on PTY exit the supervisor MUST apply the pin's `on_exit` policy (never / always / on-failure).

The tabbar chip for a pin SHALL show its current health: `●` while an instance
is running, `○` when it is stopped, and `✖` when its latest down outcome is a
failure. A configured respawn that fails to create a new pane SHALL be shown as
failed, and the status line and host log SHALL include the pin name and spawn
error. A failed pin summon SHALL also identify the pin and spawn error in its
status feedback. Spawn diagnostics SHALL preserve a useful cause without
exposing command-line arguments. A live instance SHALL take precedence over
down instances when a pin allows multiple instances.

#### Scenario: Toggle a pin

- **WHEN** the user invokes a pin's keybind and the pin is not running
- **THEN** the pin launches; invoking it again focuses the running pin

#### Scenario: Pin dies and restarts

- **WHEN** a pin with `on_exit = always` exits
- **THEN** the supervisor restarts it

#### Scenario: Pin chip shows an unsuccessful respawn

- **WHEN** a pin is configured to restart after an exit but its respawn fails
- **THEN** its tabbar chip shows the failed `✖` glyph
- **AND** the status line and host log identify the pin and spawn error

#### Scenario: A failed summon reports the spawn cause

- **WHEN** the user summons a pin and creating its pane fails
- **THEN** the status feedback identifies the pin and a safe spawn cause

#### Scenario: Pin chip shows the latest down outcome

- **WHEN** multiple instances of one pin are down and the latest exit failed
- **THEN** the chip shows `✖`, even if an earlier exit stopped cleanly

#### Scenario: A live pin instance takes chip precedence

- **WHEN** at least one instance of a pin is still running
- **THEN** the chip shows the running `●` glyph

### Requirement: Pins have scope and location

Each pin SHALL declare a scope (global or workspace) and a location (strip or float), and the supervisor MUST dedupe singletons by name on summon.

#### Scenario: Workspace-scoped pin

- **WHEN** a workspace-scoped pin is summoned
- **THEN** it is associated with the matching workspace session, not globally
