Twemoji Mozilla 0.7.0 (`fonts/TwemojiMozilla.ttf`), a COLR/CPAL v0 colour emoji
face. Bundled only with the `bundled-emoji` cargo feature of `thegn-gfx`.

Source: https://github.com/mozilla/twemoji-colr (the file is the one Firefox
ships).

The font tooling is Apache-2.0 (Mozilla Foundation); the emoji artwork is
Twemoji, CC-BY-4.0 (Copyright Twitter, Inc. and other contributors).
**Attribution is required** wherever the font is distributed:

> Twemoji graphics by Twitter, Inc. and other contributors, licensed under
> CC-BY 4.0, https://github.com/twitter/twemoji

The upstream LICENSE.md follows.

---

## License for the Code

Copyright 2016-2018, Mozilla Foundation

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.

## License for the Visual Design

The Emoji art in the twe-svg.zip archive comes from
[Twemoji](https://twitter.github.io/twemoji), and is used and redistributed
under the CC-BY-4.0 [license terms](https://github.com/twitter/twemoji#license)
offered by the Twemoji project.

### Creative Commons Attribution 4.0 International (CC BY 4.0)

https://creativecommons.org/licenses/by/4.0/legalcode
or for the human readable summary: https://creativecommons.org/licenses/by/4.0/

You are free to **Share** (copy and redistribute the material in any medium or
format) and **Adapt** (remix, transform and build upon the material for any
purpose, even commercially), as long as you follow the license terms:
**Attribution** — you must give appropriate credit, provide a link to the
license, and indicate if changes were made, in any reasonable manner but not in
any way that suggests the licensor endorses you or your use.

## Alternative

Noto Color Emoji (SIL OFL 1.1, bitmap CBDT, about 10.7 MB) also renders: load it
at runtime with `CosmicText::register_font(bytes)` rather than bundling it.
