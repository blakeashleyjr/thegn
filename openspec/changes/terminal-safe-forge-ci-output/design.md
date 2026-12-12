# Design — terminal-safe forge and CI output

Text is preserved in provider models and sanitized only when it is rendered or
serialized for terminal-facing output. The core policy owns character
classification; display cells replace unsafe scalars, CI logs keep their
established control escape spelling while removing format controls, and JSON
escapes terminal-sensitive scalars without changing parsed values.

The change touches panel and sidebar rendering, CLI stdout, and desktop
notifications. It does not change event-loop wake paths, persistence, or
SQLite schema.
