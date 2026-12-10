# Demo media

This is the launch-ready `storm` theme set for README, landing-page, and social
reuse. Every still is 1280×720; `social-preview.png` is 1280×640 for GitHub's
social-preview upload. The fixture content is synthetic (`atlas`,
`feature/review-pane`, and `docs-refresh`) and contains no user paths, names,
emails, hostnames, tokens, or live repository data.

Privacy scan: passed. The frames are generated from
[`scripts/generate-demo-media.py`](../../../scripts/generate-demo-media.py),
then checked for dimensions and the expected sanitized frame set by
[`scripts/check-demo-media.py`](../../../scripts/check-demo-media.py).

| File                 | Use           | Story                             |
| -------------------- | ------------- | --------------------------------- |
| `01-overview.png`    | README lead   | One session and the worktree tree |
| `02-worktrees.png`   | README / site | Parallel worktrees                |
| `03-palette.png`     | Site          | Command palette                   |
| `04-review.png`      | Site          | Diff and PR review                |
| `05-merge-queue.png` | Site          | Local merge queue                 |
| `06-agent-pane.png`  | Site          | Agent-ready panes                 |
| `07-sandbox.png`     | Site          | Sandbox admission and policy      |
| `08-search.png`      | Site          | Cross-pane search                 |
| `09-drawer.png`      | Site          | Files drawer and pinned tools     |
| `10-media.png`       | Site          | Native chrome and media           |
| `social-preview.png` | GitHub        | 1280×640 social preview           |

Regenerate after changing the shot list with:

```sh
python3 scripts/generate-demo-media.py
python3 scripts/check-demo-media.py
```

Generation requires Chromium or Google Chrome on `PATH` (or an installed
Chromium/Google Chrome app on macOS).
