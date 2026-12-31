## Licence handling for dual-licensed crates

- Where a crate offers a choice (for example `r-efi` is `MIT OR Apache-2.0 OR LGPL-2.1-or-later` and `self_cell` is `Apache-2.0 OR GPL-2.0-only`), thegn takes it under the permissive option (MIT or Apache-2.0). No crate in the list requires thegn itself to be copyleft.
- The ICU4X crates (`icu_*`, `zerovec`, `yoke` and their relatives) and the data tables in `unicode-ident` are `Unicode-3.0`, Copyright Unicode, Inc.

## Vendored source

- `vendor/alacritty_terminal` (alacritty_terminal 0.26.0 with a patch that puts the PTY modules behind a `pty` feature, see `vendor/alacritty_terminal/PATCH.md`): Apache-2.0, Copyright 2020 The Alacritty Project, from <https://github.com/alacritty/alacritty>. The licence text is below.

## Fonts

- `DejaVuSans.ttf`, `DejaVuSansMono.ttf`, `DejaVuSansMono-Bold.ttf` and `DejaVuSansMono-Oblique.ttf` (in `gui/thegn-gfx/fonts`) are compiled into every build, from <https://dejavu-fonts.github.io>. They are under the Bitstream Vera and Arev licences, with the DejaVu changes in the public domain. The licence text is below.
- `TwemojiMozilla.ttf` (Twemoji Mozilla 0.7.0, in `gui/thegn-gfx/fonts`), from <https://github.com/mozilla/twemoji-colr>, is compiled in only with the `bundled-emoji` feature, which is off by default and which the Android build does not enable. The font tooling is Apache-2.0, Copyright 2016-2018 Mozilla Foundation. The artwork is CC-BY-4.0 (<https://creativecommons.org/licenses/by/4.0/>): Twemoji graphics by Twitter, Inc. and other contributors, licensed under CC-BY 4.0, <https://github.com/twitter/twemoji>.

## Toolchain libraries linked into the app

- The Rust standard library: `MIT OR Apache-2.0`, Copyright The Rust Project Developers, from <https://github.com/rust-lang/rust>.
- The LLVM runtime support libraries (compiler-rt builtins and libunwind) that the Android NDK links into native code: `Apache-2.0 WITH LLVM-exception`, from <https://github.com/llvm/llvm-project>.

The Android app declares no Maven dependencies; its one Java class, its shaders and its icon are thegn's own.

## NOTICE texts

Third-party notice carried by `cfg_aliases` (`NOTICES.md`):

```text
The `cfg_aliases!` macro uses a lot of the code from the
`tectonic_cfg_support::target_cfg!` macro, which is under the MIT License.
Copyright (c) the Tectonic Project contributors.
```

Third-party notices carried by `uds_windows` (`THIRDPARTYNOTICES`, Windows builds only), all under the MIT licence:

```text
rust: Copyright 2016 The Rust Project Developers
mio: Copyright (c) 2014 Carl Lerche and other MIO contributors
miow: Copyright (c) 2014 Alex Crichton
```

## Licence texts

MIT, for the notices above:

```text
Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

DejaVu fonts:

{{include gui/thegn-gfx/fonts/LICENSE-DejaVu}}

Apache-2.0:

{{include LICENSE-APACHE}}

The full text of every other licence ships in the corresponding crate's source on crates.io.
