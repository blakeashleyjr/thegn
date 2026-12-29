# Demo media

This is the launch-ready `storm` theme set for README, landing-page, and social
reuse. Every still is 1280×720; `social-preview.png` is 1280×640 for GitHub's
social-preview upload. The PNG fixture content is synthetic (`atlas`,
`feature/review-pane`, and `docs-refresh`).

Each still below received a visual review for personal data and a PNG metadata
review; no personal data or ancillary PNG metadata was found. The hero GIF and
MP4 came from the supplied launch kit, whose capture plan specifies synthetic
sessions and public upstream repository history. Both files match the kit
byte-for-byte. They received a visual review across extracted frames and a
container metadata review; no personal data or private repository content was
found. The clip contains the visible pane title `ionice -`; its publication
approval is pending owner confirmation. The checker binds each recorded review
to the exact exported bytes by verifying its SHA-256 digest. Replacing a file,
even with one of the same dimensions, invalidates its recorded review until the
manifest is reviewed and updated. The current stills are generated from
[`scripts/generate-demo-media.py`](../../../scripts/generate-demo-media.py),
then checked by [`scripts/check-demo-media.py`](../../../scripts/check-demo-media.py).

| File                 | Use           | Story                              | SHA-256                                                            | Review                                        |
| -------------------- | ------------- | ---------------------------------- | ------------------------------------------------------------------ | --------------------------------------------- |
| `01-overview.png`    | README lead   | One session and the worktree tree  | `80cd18a01e3e182bc2239fd20b56a8405c50b2f1f120f2c39a396f229b0cb5ed` | Visual + PNG: clear                           |
| `02-worktrees.png`   | README / site | Parallel worktrees                 | `84619fc1d37f5bac3845961df7f96ab0f9e5ecbd9f7bf3f05b5ddfd53f1be9fc` | Visual + PNG: clear                           |
| `03-palette.png`     | Site          | Command palette                    | `44a948857a78fbd3975354e0bed15eda3950e89c667b54f739198e17bfcc6cf0` | Visual + PNG: clear                           |
| `04-review.png`      | Site          | Diff and PR review                 | `1e71f7bde4fad60aaa00e2df6c72e35c0b361a649622e19ed9d9151ddb38a80b` | Visual + PNG: clear                           |
| `05-merge-queue.png` | Site          | Local merge queue                  | `b0fd1048733f2749cf308c45f22339fe7bc187a572f6ae10b36c483ba52f20dd` | Visual + PNG: clear                           |
| `06-agent-pane.png`  | Site          | Agent-ready panes                  | `188fab7cc14c8d08fe2a70ab37105274b1fad0ae041bb1a62741cc37a84d7595` | Visual + PNG: clear                           |
| `07-sandbox.png`     | Site          | Sandbox admission and policy       | `8b5aafe616047bc508045f89feb84a30138eb1a152842ad8e9ce152bc45e2967` | Visual + PNG: clear                           |
| `08-search.png`      | Site          | Cross-pane search                  | `c0437b63d9592c6b9cac03addfede2bfabc31e85ca79cdbfd474a962fdfc2bea` | Visual + PNG: clear                           |
| `09-drawer.png`      | Site          | Files drawer and pinned tools      | `ede69ff781c2e20a879daa84046f6a45ba2ef83f8779f3626a89a9fe2181bc55` | Visual + PNG: clear                           |
| `10-media.png`       | Site          | Native chrome and media            | `b521be4fa5c15da2e14d2d9f1580205cb70042accff8626e23a770349e3ae48e` | Visual + PNG: clear                           |
| `social-preview.png` | GitHub        | 1280×640 social preview            | `708f255bc16b07c64547a19ea7124af09477480a3800e8c6752f08a4eab01c69` | Visual + PNG: clear                           |
| `hero.gif`           | README lead   | Worktree navigation, panes, review | `60a6293e34e8a138522662c5f6005cf2c1f161ca6d7404d747d05c30be203800` | Visual + GIF metadata: title approval pending |
| `hero.mp4`           | README link   | Worktree navigation, panes, review | `14aff94907b627fb4275da98feea91e12d0e175826fbba725f358e1ff4a9d4b9` | Visual + MP4 metadata: title approval pending |

Regenerate after changing the shot list with:

```sh
python3 scripts/generate-demo-media.py
python3 scripts/check-demo-media.py
```

Generation requires Chromium or Google Chrome on `PATH` (or an installed
Chromium/Google Chrome app on macOS). Chromium runs with its process sandbox
enabled and uses a temporary browser profile.
