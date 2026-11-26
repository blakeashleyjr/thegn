#!/usr/bin/env bash
# Build the browser bundle into gui/web/dist:
#   thegn_gui_bg.wasm + thegn_gui.js (wasm-bindgen --target web) + index.html.
# Serve dist/ with any static server, e.g. `python3 -m http.server -d gui/web/dist 8090`.
#
# Needs the wasm32-unknown-unknown std (`rustup target add wasm32-unknown-unknown`)
# and the wasm-bindgen CLI at exactly the crate's version (0.2.130). By default
# the CLI is <repo>/target/tools/bin/wasm-bindgen; override with WASM_BINDGEN.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
gui="$(dirname "$here")"
repo="$(dirname "$gui")"
dist="$here/dist"
bindgen="${WASM_BINDGEN:-$repo/target/tools/bin/wasm-bindgen}"
profile="${PROFILE:-release}"

if [[ ! -x "$bindgen" ]]; then
  echo "build.sh: wasm-bindgen CLI not found at $bindgen (set WASM_BINDGEN)" >&2
  exit 1
fi
want="0.2.130"
have="$("$bindgen" --version | awk '{print $2}')"
if [[ "$have" != "$want" ]]; then
  echo "build.sh: wasm-bindgen CLI is $have, the crate is $want; they must match" >&2
  exit 1
fi

cd "$gui"
# A cdylib only for this build: native builds of thegn-gui never link one.
# `strip = true` (the release profile) also drops the `target_features`
# section wasm-bindgen reads; strip debuginfo only.
# Fat LTO with one codegen unit for the bundle only (native keeps thin LTO):
# measured 2026-11-19 on this bundle, 12.29 MB -> 10.39 MB after wasm-opt
# (4.57 -> 4.00 MB gzip) with no change to the optimisation level.
CARGO_PROFILE_RELEASE_STRIP=debuginfo CARGO_PROFILE_RELEASE_LTO=fat CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 cargo rustc -p thegn-gui --lib --crate-type cdylib \
  --target wasm32-unknown-unknown --profile "$profile"

out_dir="release"
[[ "$profile" == "dev" ]] && out_dir="debug"
# CARGO_TARGET_DIR relocates the build products (a private gate build, a shared
# box target dir); the default is the workspace's own target/.
wasm="${CARGO_TARGET_DIR:-$gui/target}/wasm32-unknown-unknown/$out_dir/thegn_gui.wasm"

rm -rf "$dist"
mkdir -p "$dist"
"$bindgen" --target web --no-typescript --out-dir "$dist" "$wasm"
if command -v wasm-opt >/dev/null 2>&1 && [[ "$profile" != "dev" ]]; then
  # --converge reruns the passes to a fixed point: measured 2026-11-19 -0.18% raw,
  # -0.26% gzip, same behaviour (-Os/-O3 gain only 0.5-0.6% gzip and change inlining).
  wasm-opt -O2 --converge --enable-bulk-memory --enable-nontrapping-float-to-int \
    -o "$dist/thegn_gui_bg.wasm" "$dist/thegn_gui_bg.wasm"
fi
# The help pages the wasm does not embed (it carries a 12 KB core): one file,
# the pages joined with an ASCII record separator (gui/thegn-gui/src/surfaces/
# help_pages.rs reads it the first time the help is opened). Same origin as the
# page, so the CSP's connect-src 'self' covers the fetch.
: >"$dist/help-pages.txt"
first=1
for page in "$repo"/docs/help/*.md; do
  [[ "$first" == 1 ]] || printf '\036' >>"$dist/help-pages.txt"
  cat "$page" >>"$dist/help-pages.txt"
  first=0
done
# Stamp the page with a content hash of the wasm (cache busting; see index.html).
build_id="$(sha256sum "$dist/thegn_gui_bg.wasm" | cut -c1-12)"

# A page served from one origin that pairs with a daemon on another (the
# supported remote setup: a static host plus `thegn serve` behind TLS) must have
# that daemon's EXACT origin in its CSP `connect-src`; the checked-in default
# allows only the page's own origin and loopback. THEGN_WEB_CONNECT_ORIGINS pins
# them at build time: space- or comma-separated bare origins such as
# `https://tg.example.net:8443`, each yielding its http(s) and ws(s) forms.
# Wildcards, paths, credentials and non-http(s) schemes are rejected, and so is a
# plaintext `http://` non-loopback origin (it would carry the bearer token and
# terminal I/O in the clear).
set -f
connect_extra=""
origin_re='^(https?)://(\[[0-9A-Fa-f:]+\]|[A-Za-z0-9]([A-Za-z0-9.-]*[A-Za-z0-9])?)(:[0-9]{1,5})?$'
extra_origins="${THEGN_WEB_CONNECT_ORIGINS:-}"
for origin in ${extra_origins//,/ }; do
  if [[ ! "$origin" =~ $origin_re ]]; then
    echo "build.sh: THEGN_WEB_CONNECT_ORIGINS entry '$origin' is not a bare http(s) origin" >&2
    exit 1
  fi
  scheme="${BASH_REMATCH[1]}"
  host="${BASH_REMATCH[2]}"
  if [[ "$scheme" == http && "$host" != localhost && "$host" != "[::1]" && ! "$host" =~ ^127(\.[0-9]{1,3}){3}$ ]]; then
    echo "build.sh: refusing plaintext non-loopback origin '$origin'; use https://" >&2
    exit 1
  fi
  connect_extra+=" $origin ws${origin#http}"
done
sed -e "s/__BUILD__/$build_id/g" \
  -e "s#connect-src 'self'#connect-src 'self'$connect_extra#" \
  "$here/index.html" >"$dist/index.html"

size="$(stat -c %s "$dist/thegn_gui_bg.wasm" 2>/dev/null || stat -f %z "$dist/thegn_gui_bg.wasm")"
gz="$(gzip -9 -c "$dist/thegn_gui_bg.wasm" | wc -c | tr -d ' ')"
echo "bundle: $dist"
echo "  thegn_gui_bg.wasm  $size bytes ($gz gzipped)"
echo "  help-pages.txt     $(stat -c %s "$dist/help-pages.txt" 2>/dev/null || stat -f %z "$dist/help-pages.txt") bytes (fetched the first time the help opens)"
[[ -z "$connect_extra" ]] || echo "  connect-src pinned:$connect_extra"
echo "  serve: python3 -m http.server -d $dist 8090  →  http://127.0.0.1:8090/#demo"
