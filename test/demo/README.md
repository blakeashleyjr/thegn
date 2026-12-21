# Scripted terminal demo

## What this is

This is an opt-in scripted session for capturing a repeatable thegn demo. It is
separate from `just e2e`; it adds no muse spec or snapshot baseline.

## Prerequisites

Build the release binary with `just release`, and install `muse` and `git`.
For a GIF or MP4, install `agg` from the asciinema project and `ffmpeg`. For a
terminal recording, install `asciinema`.

## Run

Run the capture driver with:

```sh
just demo-script --out ./demo-out
```

The default binary is `target/release/thegn`. Set `THEGN_BIN` to use a different
built binary, or pass `--bin PATH` to the driver. `--size WxH` changes the
terminal dimensions. `--no-prompt` prints manual directions and continues
without waiting for Enter.

The driver creates a throwaway repository and isolated HOME, XDG directories,
git configuration, runtime directory, and private muse socket. The shell,
agent shim, and Git identity are committed under `.hero-fixtures` in the
synthetic repository so a worktree scoped sandbox can see them.
The `just demo-hero` launcher passes only `PATH`, `HOME`, and an optional
`THEGN_BIN` into the capture shell; clone, daemon, Muse, and cleanup commands
then use their own private allowlist.

## What you get

- `demo-out/*.txt` contains the named text snapshots from the steps file.
- `demo-out/trace/output.cast` is an asciinema v2 cast from the post-reattach
  launch.
- `demo-out/trace-before-detach/output.cast` is the cast captured before
  detaching.

The private fixture is removed when the driver exits. The output directory is
kept for review and capture.

## Make a GIF

Use `agg` on the pre-detach cast:

```sh
agg demo-out/trace-before-detach/output.cast demo.gif
```

Font size, theme, and playback speed (including `agg`'s `--speed`) are the
owner's capture choices.

## Make a live asciinema recording instead

`asciinema rec -c "just demo-script"` records the driver's own output, not
thegn. To record thegn itself in your terminal, run the steps by hand using
`steps.tsv` as the shot list.

## Manual steps

- Choose the plain shell entry in the new-worktree picker and name the branch
  `demo-feature` if prompted. Muse cannot assert the picker wording because it
  is not a stable documented prompt.
- Accept the `Alt-X` confirmation if it appears. Muse cannot assert the prompt
  wording; verify that `demo-feature` remains with `git branch --list` in the
  fixture repo.
- Narrate the distinction between lowercase `Alt-x` closing a pane and
  uppercase `Alt-X` removing the worktree while keeping its branch. This is
  human narration, so muse cannot assert it as terminal output.

The steps file marks each manual direction. Use `--no-prompt` to print those
directions and continue automatically.

## Troubleshooting

If a step times out, inspect `demo-out/*.txt` and run `muse session logs demo`
while the session is available. The driver prints the isolated
`XDG_RUNTIME_DIR`; use that same directory when
running `thegn daemon stop` to clear a stale daemon.

The driver traces before closing the session, then stops the private Muse
daemon and thegn daemon before removing their runtime directory. Normal and
signal cleanup use the same private environment and socket.

## Hermetic check

Run `just demo-script-check` to validate the steps, documented key chords, the
driver's shell syntax, its dry-run mode, and the 11-row headline-feature clip
contract in [`docs/launch/feature-clips.md`](../../docs/launch/feature-clips.md).
The check launches neither thegn nor muse.

The driver saves local muse cast files; it does not create or publish a GIF or
video. No GIF is committed by this lane.

## Post-process a capture

The checked-in recipe turns the pre-detach cast into a shareable MP4 with a
gentle zoom/pan, timed captions, and key labels:

```sh
just demo-postprocess \
  --input demo-out/trace-before-detach/output.cast \
  --output demo-out/demo.mp4
```

`.cast` input is rendered through `agg` into a temporary GIF; GIF or video input
goes straight to `ffmpeg`. The recipe is `test/demo/overlays.tsv`: `caption`
and `key` rows are `kind<TAB>start<TAB>end<TAB>text`, while its single `zoom`
row is `zoom<TAB>factor<TAB>pan-x<TAB>pan-y`. Use `--font-file` when the
capture must use a specific installed font. `--dry-run` prints the exact
external commands without requiring either binary.

This recipe keeps camera movement global to the clip; the hero renderer below
adds timed, eased camera moves. Narration/audio mixing and VHS import remain
follow-ups.

## Hero clip

The 15-20 s hero clip shows the core loop in six beats: open a repo, a
worktree as a tab, split panes, launch a sandboxed agent, review its diff, and
merge through the local queue. The steps accept the default shell picker row,
filter for `demo-agent`, enqueue its changed worktree, use Integrate, and check
that `main` contains the agent's README change before saving the merge shot.
The throwaway repo uses `gate_sandbox = "off"` with its no-op gate, so capture
does not require the default Linux bwrap gate on the documented Mac host.

Three checked-in files drive the capture and render:

- `hero-capture.sh` is the clean-room capture driver. It clones a popular OSS
  repository at a pinned tag (`--repo`, `--rev`; default ripgrep 14.1.1) into a
  throwaway HOME with private XDG, git, runtime and muse directories, a neutral
  `$ ` prompt, and an allowlisted environment for clone, daemon, session and
  cleanup commands. The tracked shell and offline `demo-agent` fixtures live
  inside the checkout, where the default worktree sandbox can mount them. The
  agent commits one documentation edit before the review beat.
  `--sandbox-backend NAME` pins the sandbox backend; otherwise thegn's default
  applies.
- `hero-steps.tsv` is the shot list. It uses the same step kinds as
  `steps.tsv`; its `cleanup` step saves the cast before it closes the session.
- `hero-timeline.tsv` is the overlay timeline in output seconds: one `length`
  row, one `caption` per beat, `key` press overlays, eased `camera` zoom/pan
  keyframes, `highlight` boxes and `cursor` emphasis halos. Coordinates are
  fractions of the frame.

Capture, then render:

```sh
just demo-hero --out ./hero-out
just demo-hero-render --input hero-out/trace/output.cast --out-dir hero-out
```

The renderer writes `thegn-hero.mp4`, `thegn-hero.webm` and a 960-pixel-wide
`thegn-hero.gif`, then checks each with `ffprobe` for the 15-20 s length and the
requested size. A take runs longer than the clip: use `--start` and `--speed`
(passed to `agg`) to fit the take to the timeline, and adjust the camera,
highlight and cursor rows to the UI positions in that take. `--dry-run` prints
the `agg` and `ffmpeg` commands. Review every exported frame for personal data
before publishing.

`just demo-script-check` runs `hero.py --selftest`: it validates the files,
checks the shell wrapper with `-c` and `-lc`, runs the agent in a throwaway Git
worktree and verifies its commit, and drives the capture driver against stub
`muse` and `thegn` binaries. The stub check verifies trace-before-close, private
Muse shutdown, inherited-environment isolation, and clean-room removal.
