# Fix tg-kit input follow-ups

## Why

Touch coordinates can produce degenerate or non-finite gesture values, and
standalone input queued around a run boundary can be lost.

## What Changes

Reject invalid touch snapshots, suppress pinch scales near zero separation,
and preserve queued standalone input when a run ends or fails.
