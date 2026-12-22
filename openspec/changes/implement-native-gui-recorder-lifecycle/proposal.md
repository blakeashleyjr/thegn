# Implement the native GUI recorder lifecycle

The native `toggle-recorder` action starts and finalizes a playable asciicast of
the composed terminal UI. Make the lifecycle explicit, report start, write and
finalization failures to the user, and ensure a later start creates a separate
recording.

This slice covers the local composed-frame recorder only. The daemon
`sessions.record` PTY recorder, profile switching and corner rendering remain
separate behaviors.
