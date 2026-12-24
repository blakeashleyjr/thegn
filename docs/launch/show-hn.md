# Show HN copy

This is the source of truth for the Show HN title, first comment and prepared
answers. Product claims below were checked against the current README, help
pages and launch evidence. Fill the two owner-only notes in the first comment
before posting; do not invent personal motivation or a daily-work story.

## Title

```text
Show HN: Thegn – A terminal multiplexer where every tab is a git worktree
```

This is 73 characters including `Show HN: `.

## First comment

Post after submitting the link to the repository. Replace both bracketed
notes in the **Why** and **Feedback** paragraphs with your own words before
posting.

> **What it is.** thegn is a terminal workspace and its own multiplexer: each
> Git repository is a project, each worktree is a tab, and panes are PTYs
> owned by a background daemon, so closing the terminal or dropping SSH leaves
> them running. A side panel shows the diff and, when configured, branch PR/CI
> state. There is a local merge queue for folding branches onto the target
> branch.
>
> **Why.** [Add the real daily problem that led you to build this, in two or
> three sentences.]
>
> **How it differs.** It is not a layer over tmux or zellij; it has its own
> compositor. Panes use a sandbox by default. The `standard` profile is an
> accident guard, while `sealed` hides home and disables networking on
> backends that can enforce it. Apple's `container` backend cannot run offline
> and refuses `sealed`. Agents are commands in panes; thegn is not tied to one
> agent product.
>
> **What is rough.** This is a public alpha. The default `standard` sandbox is
> not a boundary against a hostile agent: the rest of `$HOME` is readable,
> networking is available, and the kernel is shared. `sealed` is stronger, but
> toolchain caches are shared read-only and there is no private-copy workspace
> yet. Interactive panes use a sandbox by default. The merge gate uses a sealed
> sandbox by default and requires local bwrap; setting `gate_sandbox = "off"`
> runs it on the host. `thegn agent run` uses its worktree's sandbox resolution;
> tests, lifecycle scripts and language servers are batch paths that run on the
> host. macOS on Apple silicon is supported, but its sandbox is best-effort.
> Windows has no release binary; WSL2 is the suggested route. The known
> limitations and security model are in the repository docs.
>
> **Try it.** There is no signup or account requirement. With Nix and flakes
> enabled, run `nix run github:blakeashleyjr/thegn`. The first run compiles the
> workspace, so expect a long build rather than a download. For other paths,
> see the Linux and macOS install instructions:
> https://github.com/blakeashleyjr/thegn#install
>
> **Privacy.** There is no analytics or crash-upload client. Stable builds
> check for releases daily by default; Git fetches, forge integrations and
> other enabled features can also use the network. See
> https://github.com/blakeashleyjr/thegn/blob/main/docs/help/privacy.md.
>
> **Feedback.** [Say what feedback would help you most: sandbox threat model,
> terminal compatibility, or what would make a worktree-based workflow useful
> to other people.]

## Prepared answers

### Is it fast? Is there a benchmark?

There is no comparison against tmux, zellij or another product. On the Mac
arm64 builder, cold and warm release-profile launches reached first-frame
submission in 116.8 ± 23.0 ms (n=22) and 85.5 ± 22.5 ms (n=38), respectively;
these are Hyperfine means ± standard deviations using a `script(1)` PTY wrapper,
not physical-paint timings. Separately, the default 14-worktree fixture used
0.0210 process CPU cores while idle over an 8-second settled window. These
results describe that machine, commit and fixture, not a general speed
guarantee. See
[`docs/performance-metrics.md`](../performance-metrics.md).

### Is it production ready? How solid is it?

No; thegn is public alpha. Linux x86_64 and macOS on Apple silicon are
supported, but rough edges remain and the known-issues page lists current
limitations. The daemon keeps panes running across client detach, but that
does not make the whole application production-ready. See
[`KNOWN_ISSUES.md`](../../KNOWN_ISSUES.md).

### Why not tmux or zellij?

tmux is still a good fit on a bare server. thegn adds worktree tabs, a diff and
PR/CI panel, and sandboxed interactive panes in one application. It has its
own Alt-based keymap and does not read tmux config. It can run inside tmux with
`extended-keys on`. Compared with zellij, it has no layout files or WASM
plugins; its plugins are out-of-process JSON programs. Do not claim it is
faster.

### What does the sandbox actually protect?

`standard` is the default accident guard: it hides well-known credential files
and documented adjacent sibling repositories where the backend can mask them
safely, blocks writes outside the worktree except approved state paths, and
leaves the rest of `$HOME` readable with network access. On systemd, a sibling
can remain visible if masking it would also hide the worktree or a mount; see
the [security model](../help/sandbox-security-model.md#profiles). It is
not a boundary against a hostile agent. `sealed` hides `$HOME`, disables
networking and drops capabilities on backends that can enforce it; Apple's
`container` backend cannot run offline and refuses `sealed`. Toolchain caches
remain shared read-only, and a private-copy workspace is not available.
Interactive panes use a sandbox by default. The merge gate uses sealed mode by
default and requires local bwrap; `gate_sandbox = "off"` runs it on the host.
`thegn agent run` uses its worktree's sandbox resolution. Tests, lifecycle
scripts and language servers are batch paths that run on the host. The Linux
bwrap end-to-end check covers sealed-home canaries and requires
`bwrap` plus usable unprivileged user namespaces. The macOS `apple` backend has
unit tests but no automated runtime coverage. See
[`docs/help/sandbox-security-model.md`](../help/sandbox-security-model.md) and
[`KNOWN_ISSUES.md`](../../KNOWN_ISSUES.md).

### Which platforms are supported?

Linux x86_64 is supported through GNU or musl release archives and the Nix
flake. macOS on Apple silicon is supported; its sandbox is best-effort and the
release archive is unsigned and unnotarized. Intel macOS has no release
binary. Windows is deferred and has no release binary; WSL2 with the Linux
x86_64 archive is the suggested route. See
[`KNOWN_ISSUES.md`](../../KNOWN_ISSUES.md).

### Does it send telemetry or make network requests?

There is no analytics SDK or crash-upload client; crash reports and logs stay
local. Do not say that the application makes no network requests. Stable
builds check GitHub for releases once a day by default. Git auto-fetch is on
by default; forge data, media art and configured services can also use the
network. AI usage gathering is on by default and uses local data; Claude and
Antigravity provider requests additionally require `[usage] allow_network = true`. See
[`docs/help/privacy.md`](../help/privacy.md).

### What is the license?

The project is dual-licensed under MIT or Apache-2.0, at the user's option.
See [`Cargo.toml`](../../Cargo.toml), [`LICENSE-MIT`](../../LICENSE-MIT) and
[`LICENSE-APACHE`](../../LICENSE-APACHE).

### What is the business model?

There is no business model announced in the repository. The project is
dual-licensed under MIT or Apache-2.0. Do not promise open-core features,
hosted sandboxes or paid plans.

### Why are there so many alpha releases?

Releases follow batches of landed work; the cadence is not a claim of feature
completeness. See the changelog.

### Why parallel agents? Isn't review the bottleneck?

Agreed. The diff panel, PR/CI view and merge queue focus on the work after an
agent stops. Do not sell the number of agents as the goal.

### Is it an AI product?

No. The shell and worktree workflow work without an agent configured. Agents
are commands that can run in panes.

### What about databases and ports per worktree?

Lifecycle hooks and port sharing are available. thegn does not provide
per-worktree database isolation; say so plainly.

## Claim sources

- Speed: [`docs/performance-metrics.md`](../performance-metrics.md) and
  [`README.md`](../../README.md#how-it-works).
- Alpha status, support and limitations: [`README.md`](../../README.md) and
  [`KNOWN_ISSUES.md`](../../KNOWN_ISSUES.md).
- Sandbox: [`docs/help/sandbox-security-model.md`](../help/sandbox-security-model.md)
  and [`docs/help/privacy.md`](../help/privacy.md).
- License: [`Cargo.toml`](../../Cargo.toml), `LICENSE-MIT` and `LICENSE-APACHE`.
- Business model: no statement found in the repository; the answer above is
  limited to that absence and the published license.
