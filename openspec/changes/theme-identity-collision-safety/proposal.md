# Collision-safe user theme identity

## Problem

Theme files use slugified names, while several readers compare embedded names
exactly. Case, punctuation, separator, and Unicode composition variants can
therefore overwrite, hide, or resolve inconsistently.

## Scope

Define one core identity function and use it in storage, scans, CLI selection,
the builder, and palette resolution. Refuse save collisions, report ambiguous
source files deterministically, reserve built-in identities, and retain the
configured active theme across the bounded scan.
