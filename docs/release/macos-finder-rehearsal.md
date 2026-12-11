# macOS Finder launch rehearsal

This is the release checklist for the generated `thegn.app` launcher. The
rehearsal is **pending**: no clean supported Mac was available for this lane,
so the observed terminal, font, writable config, and launch result below must
be filled from a real run before this path is marked verified. Do not copy
expected values into the observation record.

The current `.app` launcher selects an installed host terminal and host font;
it does not itself bundle Alacritty or Fira Code Nerd Font. The existing Nix
batteries command bundles those components but is a shell launch path, not the
generated Finder app. This checklist therefore does not claim a Finder launch
of the macOS batteries composition until the clean-host run proves that path.

## Rehearsal procedure

Use a fresh Apple-silicon macOS account with no prior Thegn config or app
bundle. Set `TAG` to the release tag under rehearsal, fetch the matching
Apple-silicon release archive and sidecar, verify both its digest and
attestation as owned by THE-52, then install into the user-local bin directory.
Generate the app from the matching source tag:

```sh
TAG=vREPLACE_WITH_RELEASE_TAG
TARGET=aarch64-apple-darwin
ARCHIVE="thegn-${TAG}-${TARGET}.tar.gz"
CHECKSUM="thegn-${TAG}-${TARGET}.sha256"
curl -LO "https://github.com/blakeashleyjr/thegn/releases/download/${TAG}/${ARCHIVE}"
curl -LO "https://github.com/blakeashleyjr/thegn/releases/download/${TAG}/${CHECKSUM}"
shasum -a 256 -c "$CHECKSUM"
gh attestation verify "$ARCHIVE" --repo blakeashleyjr/thegn
tar -xzf "$ARCHIVE" thegn thegn-musl
mkdir -p "$HOME/.local/bin"
install -m 755 thegn "$HOME/.local/bin/thegn"
install -m 755 thegn-musl "$HOME/.local/bin/thegn-musl"
export PATH="$HOME/.local/bin:$PATH"
git clone --branch "$TAG" https://github.com/blakeashleyjr/thegn.git thegn-rehearsal
cd thegn-rehearsal
mkdir -p "$HOME/.config/thegn" "$HOME/Applications"
CONFIG="$HOME/.config/thegn/alacritty.toml"
if [ ! -e "$CONFIG" ]; then cp config/alacritty.toml "$CONFIG"; fi
chmod u+rw "$CONFIG"
ALACRITTY=/absolute/path/to/user-local/alacritty
./packaging/macos/make-app.sh \
  --bin "$(command -v thegn)" \
  --dest "$HOME/Applications" \
  --terminal "$ALACRITTY" \
  --alacritty-config "$CONFIG"
```

Before launch, record the selected terminal executable and font from the clean
account. The Finder app uses the terminal selected by
`packaging/macos/make-app.sh`; if a specific user-local terminal is part of the
release candidate, pin it with `--terminal PATH` and supply its writable config
with `--alacritty-config PATH`. Do not count a host-installed terminal or font
as bundled evidence. If the only working path delegates those components to
the host, record that as a failed batteries acceptance result.

Launch `~/Applications/thegn.app` from Finder. In the opened terminal, run
`thegn doctor` and `thegn config path`. Record the terminal name/version,
resolved font family, config path and write result, and Thegn version. Confirm
that the config is under the account's config directory and is writable; also
confirm an existing unrelated Alacritty config, if present, is unchanged.

Upgrade the same channel and regenerate the app against the upgraded binary:

```sh
TAG=vREPLACE_WITH_UPGRADE_TAG
TARGET=aarch64-apple-darwin
ARCHIVE="thegn-${TAG}-${TARGET}.tar.gz"
CHECKSUM="thegn-${TAG}-${TARGET}.sha256"
curl -LO "https://github.com/blakeashleyjr/thegn/releases/download/${TAG}/${ARCHIVE}"
curl -LO "https://github.com/blakeashleyjr/thegn/releases/download/${TAG}/${CHECKSUM}"
shasum -a 256 -c "$CHECKSUM"
gh attestation verify "$ARCHIVE" --repo blakeashleyjr/thegn
tar -xzf "$ARCHIVE" thegn thegn-musl
install -m 755 thegn "$HOME/.local/bin/thegn"
install -m 755 thegn-musl "$HOME/.local/bin/thegn-musl"
./packaging/macos/make-app.sh \
  --bin "$(command -v thegn)" \
  --dest "$HOME/Applications" \
  --terminal "$ALACRITTY" \
  --alacritty-config "$CONFIG"
```

Launch from Finder again and record the new version and whether the user-local
config was retained. Uninstall, then confirm the installed binary and generated
app are removed while the user config and Thegn state remain:

```sh
rm -rf "$HOME/Applications/thegn.app"
rm -f "$HOME/.local/bin/thegn" "$HOME/.local/bin/thegn-musl"
```

## Observation record

Fill this section only after completing the procedure on a clean supported Mac.

- Date and macOS version:
- Architecture and machine identifier (use a non-personal identifier):
- Release tag, binary SHA-256, and THE-52 verification reference:
- Install and app-generation command output:
- Finder launch result:
- Observed terminal and version:
- Observed font family and source (bundled or user-local path):
- `thegn doctor` terminal/font/config/launcher results:
- Writable config path and write result:
- Upgrade result and config preservation:
- Uninstall result and preserved config/state:
- Deviations, failures, and recovery:

The automated launcher-path check is `test/macos/batteries-finder-smoke.sh`.
It exercises the generated app entrypoint through the generated bundled
`Resources/launch.sh` using a terminal shim, then verifies failure when a
required bundled environment file is absent. It is a structural smoke check,
not a substitute for the Finder observation above.
