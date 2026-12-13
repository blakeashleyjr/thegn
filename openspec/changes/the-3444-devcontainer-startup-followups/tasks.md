# THE-3444 checklist

- [x] Print the exit integer or "terminated by a signal" for nonzero exits.
- [x] Wait (bounded) for a NotStarted owner; otherwise refuse as NotStarted(Busy).
- [x] Choose the error or last non-blank stderr line and strip control bytes.
- [x] Regression tests in `platform/devcontainer_startup_tests.rs`.
