# Kaneo project tasks in the Issues view

Linear: THE-2577

## Why

The Issues view currently shows generic issue rows and does not let a user
choose a Kaneo project or manage its tasks. Kaneo's provider backend supports
these operations, but the router's legacy accessor selects the first Kaneo
account and cannot safely serve a multi-account view.

## What changes

- The Issues view can select a configured Kaneo account and one of its
  projects, then browse that project's board.
- Users can create tasks, comment, attach or remove labels, and move tasks
  between projects and board columns.
- Every request carries the selected account and project/task identity through
  the tracker service. The service verifies project and task membership before
  writes and reports unavailable permissions, pending work, success, and
  failure without discarding the selection.
- Authentication remains in Connections.

## Impact

No core domain dependency on the host or UI is added. Tracker HTTP requests
remain in the service layer and run asynchronously off the render loop.
