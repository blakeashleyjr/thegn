# Testing the GUI

Everything here runs from the repo root and, because the GUI graph (wgpu, winit,
cosmic-text, the vendored alacritty) is heavy, **on the build box** rather than a
busy laptop:

```sh
target/tools/bx sync                                   # ship the tree
target/tools/bx run 'cd gui && CARGO_BUILD_JOBS=8 cargo test'     # the lot
target/tools/bx run 'just gui-test'                    # same, as a recipe
just gui-lock-check                                    # fails if manifests/path crates changed without a lock update
cd gui && cargo update --workspace                    # refresh the GUI lock after a dependency change
```

The GUI is its own Cargo workspace (`gui/`). Root `just lint` and `just ci`
check GUI lock freshness with `just gui-lock-check`; renderer compilation and
test execution remain separate in `just gui-test`.

## One gate: `just gui-ci`

Run the GUI aggregate gate on the Linux VM. It runs `gui-clippy`, `gui-test`,
`gui-golden`, `gui-gpu-test`, the wasm type-check (`check-wasm.sh --no-build`),
`cargo deny check`, and the Windows MSVC compile check. It is separate from
`just ci` because `gui/` is its own Cargo workspace. The wasm size budget joins
the gate in G8a.

## The layers

| #   | Layer                  | Where                                                                                               | Needs                           | What it catches                                                                                                                                               |
| --- | ---------------------- | --------------------------------------------------------------------------------------------------- | ------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1   | **Unit**               | `src/**` `#[cfg(test)]`                                                                             | nothing                         | the logic of one function or module: keymap, fuzzy match, sidebar model, pacer policy, upload planning, work shape                                            |
| 2   | **Property**           | `thegn-gui/tests/prop_*.rs`, `thegn-gfx/tests/prop_grid.rs`                                         | nothing                         | invariants over random inputs: layout, hit-testing, the app state machine (incl. the observer-safety property), pacing, incremental-vs-scratch grid rendering |
| 3   | **Scene-dump goldens** | `src/view/tests/golden.rs`, `thegn-gfx/tests/scene_golden.rs` + `tests/golden/**/*.txt`             | nothing                         | what is drawn, as text: every quad, text run and hit region per zone. Reviewable in a plain diff                                                              |
| 4   | **CPU pixel goldens**  | `thegn-gui/tests/pixels.rs`, `thegn-gfx/tests/golden_png.rs` + `tests/golden/*.png`                 | nothing (`cpu` feature)         | what the user sees: the whole app through the software renderer, 11 states x 3 sizes (33 PNGs). No GPU, no driver                                             |
| 5   | **Input vectors**      | `thegn-gui/tests/input_vectors.rs` + `tests/vectors/*.tsv`                                          | nothing                         | key press -> PTY bytes, per terminal mode, and platform layout quirks (AltGr, Option, Cyrillic Ctrl)                                                          |
| 6   | **GPU tests**          | `thegn-gfx/tests/offscreen.rs`, `gpu_vs_cpu.rs`, `thegn-gui/tests/gpu_vs_cpu.rs`                    | an adapter (lavapipe is enough) | the real WGSL shaders executing; GPU-vs-CPU agreement (how far to trust layer 4)                                                                              |
| 7   | **Browser checks**     | `test/native-client-demo/` (`check-csp.sh`, `serve-demo.sh`), `web/build.sh`, `just gui-check-wasm` | a browser / the wasm toolchain  | the page, the CSP hashes, the wasm build and its size budget                                                                                                  |

Layers 1-5 run in a plain `cargo test` with no display and no GPU. Layer 6 skips
loudly without an adapter; layer 7 is a script.

### Layer 2: property tests (proptest)

```sh
target/tools/bx run 'cd gui && cargo test -p thegn-gui --test prop_layout --test prop_hit --test prop_app --test prop_pacing'
target/tools/bx run 'cd gui && cargo test -p thegn-gfx --test prop_grid'
target/tools/bx run 'cd gui && PROPTEST_CASES=5000 cargo test -p thegn-gfx --test prop_grid'   # a long soak
```

- `PROPTEST_CASES=n` overrides the case count of every property test (the
  defaults are sized for a normal run: 40-512 cases per test).
- A failure prints the **shrunk minimal input** and writes the seed to a
  `proptest-regressions/` file next to the test (for `thegn-gfx` tests:
  `tests/prop_grid.proptest-regressions`). **Commit that file**: the case replays
  first on every later run, so a fixed bug stays fixed.
- To rerun one test: `cargo test -p thegn-gui --test prop_app -- <test name>`.
  Recorded seeds replay automatically; nothing else is needed to reproduce.
- What the suites assert:
  - `prop_layout`: zones never overlap or leave the window (zero and tiny windows
    included); panes tile the centre exactly; minimum sizes hold; layout is
    deterministic; a splitter drag leaves a valid tree.
  - `prop_hit`: every point has one stable answer, the painted map agrees with the
    throwaway map, what a probe returns is where the layout says it is, points
    outside the window hit nothing, every painted control is reachable at its
    centre.
  - `prop_app`: random events (keys, clicks, wheel, resize, scale, IME, paste,
    actions, every `NetEvent`) keep the invariants: active tab in range, every
    focus in its tree, pane table == tabs' panes, **observer panes never emit
    input or resize, kill only for interactive panes**, every removed pane is
    detached, a quiet app asks for no frame.
  - `prop_pacing`: with a virtual clock, no frame without damage, no damage waits
    more than one interval, input is immediate, bursts coalesce, a hidden window
    keeps its damage.
  - `prop_grid` (`thegn-gfx`): an incrementally updated grid list equals a
    from-scratch build, through edits, scrolls (hinted and found by hash),
    resizes, cursor and focus changes.

### Text geometry guard

`thegn-gui/tests/geometry.rs` paints every surface (palettes, pickers, queues,
checks, inbox, help, keymap, sidebar, panel, settings, dialogs, menus, toasts,
usage, monitor) at scales 1.0, 1.25, 1.5, 2.0 and 2.65 against the three golden
window sizes and 1273x871, and checks what the painter recorded
(`tests/common/geometry.rs`): no two drawn texts intersect, none leaves the row
or chip it is in, none leaves its modal box or the window. Goldens only say a
picture did not change; this says it is not wrong. A new surface is covered by
adding its scene to `all_scenes()`.

```sh
target/tools/bx run 'cd gui && cargo test -p thegn-gui --features thegn-gfx/cpu --test geometry'
```

### Frame cost (no GPU)

`thegn-gui/tests/frame_cost.rs` (`--ignored`, run in `--release`) prints what a
frame costs the app itself: update, plan, zone rebuild and upload planning, for
an idle frame, a pane-output frame, a hover frame and an overlay open. It is the
Monitor overlay's "frame cost" minus what only a GPU path has.

### Layer 4: CPU pixel goldens

The demo-mode app (built-in fake data, scripted output; no daemon) is driven
through its public event surface into states, painted by the real `View`, and
rasterised by `CpuRenderer`. States: empty, one pane, three panes, palette with a
filter, sidebar hidden, panel hidden, observer fitted to its pane, scrolled pane,
panel errors (not configured / none / unavailable), the pairing confirmation,
reconnecting. Sizes: 1280x800@1.0, 1600x1000@2.0, 955x654@2.65.

```sh
target/tools/bx run 'just gui-golden'            # compare
target/tools/bx run 'just gui-golden-update'     # re-record (THEGN_GUI_UPDATE_GOLDEN=1 / THEGN_GFX_UPDATE_GOLDEN=1)
```

- Goldens are `thegn-gui/tests/golden/<state>_<w>x<h>@<scale>.png`.
- Compared with +-3 per channel on at most 60 pixels. On a mismatch the test
  writes `<name>.actual.png` and `<name>.diff.png` (red = changed) next to the
  golden and prints all three paths.
- **Every run copies the frames to `<repo>/target/gui-shots/<name>.png`**, so you
  can open the app's rendering without a GPU. After a re-record, open them and
  look; the images are the point. On the box: `target/tools/bx pull
target/gui-shots`.
- Determinism: bundled fonts only, demo scripts are stepped (never slept), no
  clock reaches the pixels. `rendering_is_deterministic` pins it.
- How faithful the CPU model is to the GPU: see layer 6. On lavapipe the largest
  per-channel difference is 1-2 on flat scenes and a handful of anti-aliased
  pixels reach ~34 on the terminal-features scene.

### Layer 5: input vectors

Add a **row**, not a test: `thegn-gui/tests/vectors/input_modes.tsv` (key or paste
-> bytes, per terminal mode) and `layout.tsv` (what the platform reported ->
bytes). The formats are documented at the top of each file; a malformed row fails
`vector_files_are_well_formed` instead of being skipped. Expectations come from
the xterm and kitty specs and `crates/thegn-term/src/input/tests.rs`, so the GUI
cannot drift from the TUI.

The harness steps no clock, so `Rig::settle` first lands every chrome animation
(`App::land_motion`): an overlay opened an instant ago is otherwise captured at
opacity 0 and the golden is a blank modal that passes forever. `Rig::cpu()` also
asserts that when an overlay is open the scene really has a visible list above
the panes (`assert_overlay_drawn`), so that bug fails loudly. Test binaries read
`CARGO_MANIFEST_DIR` at run time (the compiled-in path is only a fallback): a
target dir shared between checkouts can hand a binary built for another checkout
to this one, whose compiled-in path would point at the other tree's goldens.

### Layer 6: GPU tests on lavapipe

`thegn-gfx/tests/offscreen.rs` runs the real pipelines but **prints SKIPPED and
passes when there is no adapter**; `THEGN_GFX_REQUIRE_ADAPTER=1` turns a missing
adapter into a failure. The `gui-gpu-test` script is Linux only. The build box
has no GPU, so use lavapipe (Mesa's
software Vulkan), supplied by nix with no sudo and no system change:

```sh
target/tools/bx run 'just gui-gpu-test'          # = test/gui/gpu-test.sh
```

The script builds `mesa` and `vulkan-loader` from the **repo's own nixpkgs pin**
(`--inputs-from`; the registry's mesa wants a newer glibc than the test binaries
link and fails with `GLIBC_2.44 not found`), points `VK_ICD_FILENAMES` at
`lvp_icd.<arch>.json` (`x86_64` or `aarch64`), puts the loader on
`LD_LIBRARY_PATH` for its own commands only, sets `THEGN_GFX_REQUIRE_ADAPTER=1`
and runs the offscreen tests and the GPU-vs-CPU comparisons. Output (adapter
name, per-scene deltas) is printed; comparison images land in
`target/gui-shots/gpu-vs-cpu/`.

### Layer 7: browser and wasm

```sh
target/tools/bx run 'just gui-check-wasm'        # test/gui/check-wasm.sh
```

Runs `cargo clippy --target wasm32-unknown-unknown -p thegn-gui --lib -- -D
warnings`, builds the bundle with `web/build.sh` (wasm-opt from the repo's nixpkgs
pin when none is on PATH) and fails when the wasm (raw or gzip) or the JS glue
exceeds `test/gui/wasm-size-budget.txt` (the measured size + 3%; the bundle is built with fat LTO and one codegen unit, see `web/build.sh`). Raise the
budget only on purpose, in a commit that says why. The wasm-bindgen CLI must be
exactly the crate's version; see the script header for where it is looked up.
For the page itself (CSP hashes, pairing links) use `test/native-client-demo/`
and the instructions in `gui/README.md` ("Browser"); a browser test of the real
canvas is manual today.

## Known bugs pinned by tests

Found by the suites above and left in place on purpose: each is an
`#[ignore = "BUG ..."]` test whose message names the fix, or an `xfail:` row in a
vector file (the test requires that it still fails, so fixing the bug fails the
suite until the marker is removed). Run the ignored ones with `cargo test ... --
--ignored`.

| Where                                          | What                                                    |
| ---------------------------------------------- | ------------------------------------------------------- |
| `thegn-gui/tests/vectors/layout.tsv` (`xfail`) | Ctrl+Shift+C reaches the program as ^C until copy lands |

The four layout / renderer bugs this table used to pin are fixed and their tests
are live: `a_cursor_that_stays_on_its_row_survives_a_scroll` (prop_grid),
`zone_edges_are_whole_pixels`, `narrow_pane_headers_keep_their_controls_apart`
(the header sheds status, then collapses its buttons; `layout::HeaderShed`) and
`palette_never_leaves_the_window` (prop_layout).

## The golden workflow

1. Change the UI.
2. `just gui-test` fails with named zones (scene dumps) and image paths (pixels).
3. Open `<name>.diff.png` / `target/gui-shots/`. If the change is intended,
   `just gui-golden-update`, **look at the new images**, commit the PNGs and text
   dumps with the code.
4. If it is not intended, the diff image shows where.

## Adding tests

- A new pure function: a unit test beside it.
- A new invariant over a space of inputs: a property in `tests/prop_*.rs` (use
  `tests/common` for the app/view rig).
- A new visible state: a function in `tests/pixels.rs` (one `golden(...)` call).
- A new key behaviour: a row in `tests/vectors/*.tsv`.
- Anything that needs the GPU goes in `tests/gpu_vs_cpu.rs` or `offscreen.rs`
  and must follow their skip-or-fail pattern.
