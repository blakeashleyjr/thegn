# Record the clean-room hero demo

Issue: THE-2635

## Why

The checked-in hero recipe must produce reviewable footage of the actual
thegn workflow. A renderer test pattern and placeholder cue positions do not
prove that the visible take shows the six requested actions.

## What Changes

- Keep capture inputs in the synthetic repository so worktree scoped sandboxes
  can access the shell wrapper, agent shim, and Git identity.
- Drive picker selection, agent launch, queue admission, and Integrate through
  scripted steps; check the agent change before review and on `main` after
  Integrate.
- Isolate capture commands from inherited configuration and credentials,
  validate custom step fields before use, and stop the private Muse daemon
  before removing its runtime directory.
- Render a 15–20 second take to MP4, WebM, and compressed GIF with captions,
  key labels, camera movement, highlights, and cursor emphasis aligned to the
  recorded actions.

## Impact

Developer workflow only: `test/demo`, `just demo-hero`, and
`just demo-hero-render`. Real media evidence remains required before delivery
can be marked complete.
