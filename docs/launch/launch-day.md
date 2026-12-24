---
title: Launch-day operations, Thursday 2026-12-03
type: feat
status: active
date: 2026-11-24
---

# Launch-day operations, Thursday 2026-12-03

The launch is the Show HN post at **Thursday 2026-12-03, 06:00 PT** (09:00 ET,
14:00 UTC). Every time below is PT. This page is the day-of plan: post times,
who watches what, the quick-fix release path, the prepared answers, and the
pinned start-here discussion.

Inputs are the launch kit researched on 2026-11-24 — `show-hn.md`,
`launch-checklist.md`, `references.md`, `blog-outline.md`,
`comparison-draft.md`, `capture-plan.md`, `feature-inventory.md`,
`readme-skeleton.md`, and the four claim audits under `claims/`. The kit lives
outside the tree; only what launch day itself needs is restated here. Facts
below were re-verified against this tree at `0.1.0-alpha.132` (2026-11-24);
where the kit and the tree disagree, the tree wins. Three things already
moved since the kit was written: the local merge queue is on by default, the
macOS wording is reconciled to "supported, sandbox best-effort", and Homebrew
is a live channel.

Treat the slot as untested and rely on presence in the thread, not on the exact
minute.

## Preconditions

Pre-launch gates from the launch checklist. If one is red on Wednesday night,
fix it before bed; nothing on this list is fixable at 05:15 on Thursday.

- The launch tag is **published** (not a draft) and marked latest, with the
  GNU, musl and aarch64-darwin archives, checksums and attestations, and
  `thegn --version` matches the release page. Decide by Tue 12-01 whether to
  cut a fresh alpha so the launch tag is newer than the last few days' fixes.
- `docs/help/privacy.md` records a startup-only trace of main commit
  `1c5b3de0ab`, which found only local Unix-socket connections and no TCP
  connection. This does not verify the launch binary; run `just net-trace` on
  that binary if its first-run behavior still needs confirmation. The trace
  does not cover later network use.
- The blog post is scheduled (or ready to flip) for 05:45 Thursday, and the
  landing site is deployed, HTTPS, link-checked, OG card rendering.
- Discussions are enabled (categories Q&A, Ideas, Show and tell) and the
  start-here discussion is posted and pinned (see
  [Pinned start-here discussion](#pinned-start-here-discussion)). The launch
  release is pinned too.
- The first HN comment is pre-written in
  [`show-hn.md`](show-hn.md), with both owner-only notes filled in.
- The README is final and the install one-liners were verified from a clean
  Linux machine and a clean Mac, as a stranger would follow them.
- Speed language is decided: unless `just bench-idle`, `just perf-t3` and
  `just bench-soak` numbers were recorded and published, no speed adjectives
  appear anywhere in public copy.
- The competitor cells in the comparison table were re-verified against each
  project's current README (the kit's `comparison-draft.md` marks the
  unverified ones).
- Two alarms are set. Sleep.

## Post times, Thursday 2026-12-03

| Time        | Action                                           | Done when                                                                                                                                            |
| ----------- | ------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| 05:15       | Pre-flight from a different machine and network. | Release published and latest; site live; README renders; install one-liners work; blog scheduled; HN account in good standing.                       |
| 05:45       | Publish the blog post.                           | Canonical link loads; OG card and images render; the site's install block matches the README.                                                        |
| 06:00       | Submit Show HN.                                  | Repo URL as the link; title from below; no tracking parameters; no voting link anywhere.                                                             |
| 06:01–06:05 | Post the first comment.                          | What it is, why, how it differs, what is rough, one-command try, feedback wanted — real values, no bracket left.                                     |
| 06:00–08:00 | Full presence in the thread.                     | Every comment answered quickly; valid criticism conceded; nothing waits more than ~30 minutes.                                                       |
| 08:00–12:00 | Thread watch plus hourly triage.                 | Issues triaged on the hour; cheap visible fixes shipped; the FAQ scratch file is growing.                                                            |
| ~12:00      | Cross-post decision.                             | At most one post per channel (r/commandline, lobste.rs, own socials), only if wanted, after the HN morning window, never as a vote push.             |
| Afternoon   | Release decision point.                          | Any hotfix release is dispatched by 15:00 or explicitly deferred to Friday.                                                                          |
| Evening     | Wrap-up.                                         | What worked and what broke is written down; README, FAQ and KNOWN_ISSUES.md updated from the thread; the pinned discussion gets a dated day-1 recap. |

### Show HN specifics

- Submit the repo URL, not the blog and not the site.
- Recommended title, 73 characters including `Show HN: `:

  ```text
  Show HN: Thegn – A terminal multiplexer where every tab is a git worktree
  ```

  Measured alternates from the kit: "…– Terminal multiplexer for coding
  agents, with sandboxed panes" (77) leads with security and invites the
  saturated "agent manager" framing; "…– Terminal workspace with a sandbox per
  git worktree" (67) is the shortest. Avoid the "10 parallel agents" framing;
  "review is the bottleneck" was the top criticism of similar launches.

- Post the first comment from [`show-hn.md`](show-hn.md) within 1–2 minutes.
  Concede what is rough before anyone else does.
- Never ask for upvotes and never share a voting link. Do not resubmit the
  same day if the post stalls; answers in a quiet thread still become FAQ
  material.

## Who watches what

This is a solo launch: one operator, two hats, so the thread and the tracker
cannot silently starve each other.

- **Thread hat** — the HN item, then its `new` and second-chance pages, plus
  any afternoon cross-post threads. Reply fast, concede valid criticism, stay
  plain. Wear it continuously 06:00–08:00, then check every ~30 minutes.
- **Tracker hat** — GitHub Issues (they arrive via the templates), the
  Discussions, and mentions. Wear it on the hour, 08:00 until close: label,
  reproduce or ask for repro, answer or file.

Coverage rules: the thread wins 06:00–08:00 and the tracker is checked only at
07:00 and 07:30; after 08:00 take ten minutes off every hour and eat at noon;
phone notifications carry both hats in between.

Watchlist — the failure classes the kit and the claim audits expect, with the
first response for each.

| Signal                                                                                  | First response                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| --------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Alt chords do nothing in an unexercised terminal (kitty, WezTerm, iTerm2, Terminal.app) | Only Ghostty and Alacritty are exercised; ask for terminal and version; point at `docs/help/terminal-compatibility.md`; label `compat`.                                                                                                                                                                                                                                                                                                                  |
| Mac first-run: pane refused, no sandbox backend                                         | That is by design — there is no host fallback. `thegn doctor` names the missing backend (Apple `container`, podman or docker); macOS sandboxing is best-effort per `docs/help/known-limitations.md`; label `install`.                                                                                                                                                                                                                                    |
| Mac: Gatekeeper hang on the browser-downloaded tarball                                  | `xattr -dr com.apple.quarantine ./thegn` **before** first launch; a denied verdict is cached, so recovery then means System Settings or a fresh extract; Homebrew installs are not quarantined.                                                                                                                                                                                                                                                          |
| Mac: Alt/Option inserts characters                                                      | Set Option as Meta/Alt; `thegn doctor` names the setting.                                                                                                                                                                                                                                                                                                                                                                                                |
| `gh auth login` friction on the tarball path                                            | The README already offers the browser-download alternative; if it keeps recurring, add a plain `curl` line to the README in the afternoon.                                                                                                                                                                                                                                                                                                               |
| Upgrade refusal: refusing database schema migration                                     | The old daemon holds the schema lease: `thegn daemon stop`, then relaunch; `just update stable <version>` does the whole sequence for the owner's instance. Label `install`; candidate line for KNOWN_ISSUES.md.                                                                                                                                                                                                                                         |
| Windows questions                                                                       | Native Windows is under development, unsupported, and has no published binary; use WSL2 with the Linux x86_64 archive. Run 45091904082 failed to compile the service test target before IPC assertions; the later attempt recorded in `677e917975` passed named-pipe and Job-Object tests but timed out during release linking with the old 40-minute budget. The current producer budget is 90 minutes, and downloaded-artifact smoke remains unproven. |
| A sandbox escape claim                                                                  | Do not argue in the thread. Reproduce quickly, then use the private channel in [SECURITY.md](../../SECURITY.md) and reply publicly only that it went to the security channel.                                                                                                                                                                                                                                                                            |
| Crash reports                                                                           | Ask for `thegn doctor` output, and for `thegn doctor bundle --out thegn-bundle.tar.gz` only with the redaction caveat from [SUPPORT.md](../../SUPPORT.md).                                                                                                                                                                                                                                                                                               |

Everything anyone asks, anywhere, goes into the FAQ scratch file. Questions
become FAQ entries, bugs become labeled issues (use the existing set in
`.github/labels.yml`: `launch-blocker`, `install`, `compat`, `known-issue`,
`needs-repro`, `confirmed`), and requests become Discussions.

## Quick-fix release path

Decision ladder, cheapest first. Always rung 1; rung 3 only for a bug that
bites many users or blocks install.

1. **Answer.** A comment with the workaround — most launch-day reports are the
   watchlist items above. Minutes.
2. **Doc fix plus pinned comment.** Edit the README or KNOWN_ISSUES.md, then a
   pinned comment pointing at the change. Under an hour, no release.
3. **Hotfix release `0.1.0-alpha.N+1`.** The condensed path below, from
   [RELEASING.md](../../RELEASING.md) (which stays normative). Budget 2–3
   hours from decision to published; the answer rung runs first so users are
   unblocked while it does.

The release path:

1. Fix on a worktree; `just quick <crate>` plus the focused
   `cargo nextest run -p <crate> <filter>`.
2. Bump `[workspace.package] version`, run `cargo build --workspace` to
   refresh `Cargo.lock`, and move the `## [Unreleased]` CHANGELOG items under a
   dated heading with the compare links.
3. Land on `main` via `thegn land` or the merge queue, and pull.
4. `just nix-build-full` — the routine gate only builds `.#thegn-nobridge`,
   and users get `.#default` with the bridge.
5. `just release-artifacts v<version>` and `just release-verify v<version>`;
   the bridge binary is required and a stale or debug build is refused.
6. Annotated tag `v<version>`, push. Approve `release-admission`; the upload
   broker publishes the draft; `verify-manifest` must end green.
7. Release notes from the RELEASING.md template, then dispatch
   `publish-release`:

   ```sh
   gh workflow run release.yml --ref main -f tag=v<version> -f operation=publish-release
   ```

8. The `publish-release` operation automatically publishes the formula to the
   Homebrew tap (`blakeashleyjr/homebrew-thegn`); approve
   `package-publication-homebrew` when prompted.

Hard rules, all from RELEASING.md:

- Retry a failed leg with "Re-run failed jobs" **on the original run**; a fresh
  run cannot take over that tag's draft.
- Never publish a draft from the GitHub UI; UI publication is break-glass only
  and requires stopping every queued or running workflow for the tag first.
- A published release is never deleted and a tag is never moved; a mistake
  gets a new tag.
- Nothing dispatches after 15:00 unless it is install-blocking, because an
  evening release finishes unattended.

Time-to-users shortcuts while a release runs: the Nix flake installs off any
ref with no release (`nix profile install github:blakeashleyjr/thegn/<ref>`),
and the two stopgaps that close most reports need no release at all —
`thegn daemon stop` after an upgrade, and the macOS `xattr` line before a
first launch.

## Prepared answers

Rules of engagement first; they are what the breakouts in the kit's research
had in common:

- Reply to every comment quickly; concede valid criticism; never ask for
  votes. Founder presence for 2+ hours matters more than the exact minute.
- Plain voice; no sentence a generic AI post could contain. Every fact below
  carries its source path in this tree.
- `[OWNER]` marks the slots only the maintainer can fill; nothing goes out
  with a bracket left in it.

| Question                                       | Answer                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | Source                                                                 |
| ---------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------- |
| Why not tmux / zellij?                         | tmux is the right tool on a bare server and the docs say so; thegn adds worktree tabs, the diff/PR/CI panel and sandboxed panes, and it runs inside tmux with `extended-keys on`. No layout files, no WASM plugins — plugins are out-of-process JSON programs. Do not claim it is faster.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    | `docs/help/comparison.md`, `docs/help/plugins.md`                      |
| Why parallel agents? Review is the bottleneck. | Agree. The merge queue, diff panel and PR review handle the work after an agent stops. The local queue is available for integrating a branch and is enabled by default. A landing requires a successful `gate_command`; when no gate is configured, the branch is held unless a trusted attestation matches the branch commit and current target tip.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | `docs/help/merge-queue.md`                                             |
| Is it fast?                                    | There is no comparison against another product. The published Mac arm64 release-profile run measured 116.8 ± 23.0 ms cold and 85.5 ± 22.5 ms warm to first-frame submission; the numbers are specific to that machine, commit and fixture, not physical-paint latency or a general guarantee.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | `docs/performance-metrics.md`                                          |
| Is it production ready?                        | No. thegn is public alpha. Linux x86_64 and macOS on Apple silicon are supported, but rough edges remain; see the known-issues page.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         | `README.md`, `KNOWN_ISSUES.md`                                         |
| What does the sandbox stop?                    | `standard` is the default accident guard: it hides well-known credential files and documented adjacent sibling repositories where the backend can mask them safely, blocks writes outside the worktree except for approved state paths, and leaves the rest of `$HOME` readable with network access available. On systemd, a sibling can remain visible if masking it would also hide the worktree or a mount. `sealed` is opt-in; it hides home, cuts network access, drops capabilities and shares read-only package caches (hook and compiler caches are private). No private-copy workspace exists yet. Interactive panes use a sandbox by default; `thegn agent run` uses its worktree's sandbox resolution. Tests, lifecycle scripts and language servers are batch paths that run on the host. The merge gate uses sealed mode by default and requires local bwrap; `gate_sandbox = "off"` runs it on the host. OCI backends are refused for sealed gate runs. The Linux bwrap end-to-end check verifies that sealed home hides test canaries while keeping the worktree and Git usable; it requires installed `bwrap` and usable unprivileged user namespaces. See the security model for backend-specific limits and launches that run on the host. | `docs/help/sandbox-profiles.md`, `docs/help/sandbox-security-model.md` |
| How was the sandbox tested?                    | Linux bwrap end to end: `just security-e2e`, `just sandbox-userns-e2e`, and `just sandbox-redteam` with `TMPDIR` set outside `/tmp`; release prerequisites and exact Linux/Mac commands are in `RELEASING.md`. The red-team matrix exercises worktree read/write controls, credential and state canaries, outside writes, mountinfo, process/kernel restrictions, network-none/filtered policy, OCI runtime sockets, and Git status/commit/local push. Resource exhaustion, daemon loss, disk pressure, host service reachability, and several runtime namespace/device attacks remain uncovered. The `apple` backend still has unit tests only, no automated runtime coverage.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | `RELEASING.md`, `KNOWN_ISSUES.md`, `test/`                             |
| Background requests?                           | No analytics or crash-upload client in the source; crash reports stay local. Stable builds check for releases daily by default. Git auto-fetch is on by default; forge data, media cover art and configured services can also use the network. AI usage gathering is on by default and uses local data; Claude and Antigravity provider requests additionally require `[usage] allow_network = true`. Do not claim "no network calls"; the privacy page inventories the clients and their gates.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | `docs/help/privacy.md`, `docs/help/ai-usage.md`                        |
| macOS?                                         | Supported on Apple silicon. The sandbox is best-effort and needs Apple `container`, podman or docker; `sealed` needs podman or docker because the `apple` backend refuses offline. The archive is unsigned: clear quarantine before first launch; Homebrew is unaffected. Set Option as Meta; `thegn doctor` names the setting.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | `KNOWN_ISSUES.md`, `docs/help/known-limitations.md`                    |
| Windows?                                       | Native Windows is under development, unsupported, and has no published binary. Use WSL2 with the Linux x86_64 archive; the opt-in MSVC run passed workspace check but failed in service IPC tests before kernel and downloaded-artifact smoke.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               | `KNOWN_ISSUES.md`                                                      |
| License? Business model?                       | The code is dual-licensed under MIT or Apache-2.0, at your option. `[OWNER: add the approved one-sentence business model statement before posting.]`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         | `Cargo.toml`, `README.md`                                              |
| Why alpha releases so often?                   | One release per batch of landed work; the cadence is not a feature-completeness signal.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | `CHANGELOG.md`                                                         |
| Databases or ports per worktree?               | Host-side lifecycle hooks and port sharing exist, both until configured; there is no per-worktree database isolation. Say so plainly.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | `docs/help/environments.md`, `docs/help/share-and-forward.md`          |
| Did AI write it?                               | Answer honestly from the owner's own process; do not guess or use a prepared claim.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | —                                                                      |

The full title, first comment and prepared answers are in
[`show-hn.md`](show-hn.md). Do not say "blazing", "seamless", "supercharge",
"revolutionary" or "AI-powered", and do not make comparative speed claims.
The published Mac arm64 measurements support only the machine, fixture and
boundaries documented in `docs/performance-metrics.md`; they do not compare
thegn with another tool.

## Pinned start-here discussion

Enable Discussions with the categories Q&A, Ideas and Show and tell, post
this, pin it, and pin the launch release. `SUPPORT.md` already sends questions
to Discussions when they are enabled, so the categories and the pin must exist
before 06:00.

Title: **Start here: known issues, where to ask, and day-1 answers**

Body (paste as-is; the links are already absolute):

> Welcome. thegn is a terminal workspace that is also its own multiplexer:
> each git repo is a project, each git worktree is a tab, and panes are PTYs
> owned by a background daemon. This is a public alpha — Linux on x86_64 and
> macOS on Apple silicon are supported; native Windows is under development
> and has no published release binary.
>
> Read these first:
>
> - Known issues: https://github.com/blakeashleyjr/thegn/blob/main/KNOWN_ISSUES.md
> - The honest limit list: https://github.com/blakeashleyjr/thegn/blob/main/docs/help/known-limitations.md
> - Install and the tour: https://github.com/blakeashleyjr/thegn#install
>
> Where to put what:
>
> - A question or an idea goes to this Discussions area (Q&A / Ideas).
> - A bug goes to a GitHub issue from the template, with `thegn doctor` output:
>   https://github.com/blakeashleyjr/thegn/issues/new/choose
> - Anything security-sensitive goes to the private channel in SECURITY.md,
>   never a public issue:
>   https://github.com/blakeashleyjr/thegn/blob/main/SECURITY.md
>
> Day-1 answers we already know:
>
> - Alt chords do nothing: your terminal must pass Alt through to the app; on
>   macOS set Option as Meta/Alt. `thegn doctor` names the setting.
> - A pane launch was refused: that is the sandbox refusing to run unsandboxed
>   — there is no host fallback. Install Apple `container`, podman or docker,
>   or read the sandbox backends page:
>   https://github.com/blakeashleyjr/thegn/blob/main/docs/help/sandbox-backends.md
> - The Mac tarball hangs on first launch: run
>   `xattr -dr com.apple.quarantine ./thegn` before launching it. Homebrew
>   installs are unaffected.
> - "Refusing database schema migration" after an upgrade: run
>   `thegn daemon stop` and relaunch — the old daemon still held the database.
>
> Show your setups in "Show and tell" — screenshots of the sidebar and panel
> are exactly what helps an alpha. The maintainer is in the launch thread
> today, so replies here may lag until the evening.

Maintenance rule: edit the top post in place and never pin a second copy. In
the evening, add a dated "day-1 recap" reply with whatever repeated in the
thread and link that reply from the top post.

## After the day

- Write down what worked and what broke while it is fresh; the kit's checklist
  owns the full retro, this page only owns the day.
- Fold the FAQ scratch file into the README or a FAQ page; move anything that
  repeated into KNOWN_ISSUES.md.
- Re-check the pinned discussion answers against anything a hotfix release
  changed, and update them in place.
- Friday: revisit the afternoon channels only if the thread is still moving;
  no HN resubmission the same week.
