# Design: Kaneo tasks in Issues

The tracker router resolves the exact configured account name before invoking
any Kaneo project, board, or task operation. A project must be listed by that
account; a task must be present on the source project's board before a move.
Generic issue mutations use the existing account-bound `IssueRef` routes.

The GUI retains account, project, and task selection as view state. Loading and
mutation replies update status text and data in place, including errors, so a
failed request does not reset the selected context. A capability response
drives disabled action states. Credentials are not surfaced in the view.
