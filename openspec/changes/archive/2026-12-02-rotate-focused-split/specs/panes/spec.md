## ADDED Requirements

### Requirement: A focused pane's split can be rotated

Thegn SHALL provide clockwise and counterclockwise split-rotation actions that
change the orientation and order of the innermost split directly containing the
focused pane's leaf slot. Clockwise rotation SHALL cycle Row[A,B] → Col[A,B] →
Row[B,A] → Col[B,A] → Row[A,B]; counterclockwise SHALL be its exact inverse.
Branch weights SHALL remain attached to their child panes as children reorder.
A lone leaf or pane whose parent is a Stack SHALL be unchanged.

#### Scenario: Rotate a side-by-side pair clockwise

- **WHEN** the focused pane is B in Row[A,B] and the user invokes
  `rotate-split-cw`
- **THEN** the split becomes Col[A,B], placing B below A, and focus remains on B

#### Scenario: A pane in a stack cannot rotate its parent split

- **WHEN** the focused pane is a member of a Stack child
- **THEN** the tree is unchanged
