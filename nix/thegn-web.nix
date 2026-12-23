# The browser client bundle (`.#thegn-web`): thegn_gui_bg.wasm + thegn_gui.js +
# index.html + help-pages.txt, exactly what `gui/web/build.sh` writes to
# `gui/web/dist`, served by `thegn serve` from `[serve].browser_bundle_dir`.
#
# The wasm-bindgen CLI must match the `wasm-bindgen` crate in gui/Cargo.lock
# (0.2.130). `build.sh` refuses a mismatch, so a nixpkgs bump that moves the CLI
# fails this build loudly instead of shipping a broken bundle. The CLI is taken
# from the `wasm-bindgen-cli_0_2_130` attribute when nixpkgs carries one, else
# from `wasm-bindgen-cli`.
{
  lib,
  stdenv,
  rustPlatform,
  rustToolchain,
  wasm-bindgen-cli,
  binaryen,
  # Filtered by nix/gui-source.nix with `withWeb = true`.
  src,
  version,
  # Daemon origins the page's CSP `connect-src` must allow (see build.sh).
  connectOrigins ? "",
}:
stdenv.mkDerivation {
  pname = "thegn-web";
  inherit version src connectOrigins;

  cargoDeps = rustPlatform.importCargoLock {lockFile = ../gui/Cargo.lock;};
  cargoRoot = "gui";

  nativeBuildInputs = [
    rustToolchain
    rustPlatform.cargoSetupHook
    wasm-bindgen-cli
    binaryen
  ];

  dontConfigure = true;

  buildPhase = ''
    runHook preBuild
    export CARGO_TARGET_DIR="$PWD/target"
    export WASM_BINDGEN=${wasm-bindgen-cli}/bin/wasm-bindgen
    export THEGN_WEB_CONNECT_ORIGINS="$connectOrigins"
    bash gui/web/build.sh
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    mkdir -p $out
    cp -r gui/web/dist/. $out/
    test -s $out/index.html
    test -s $out/thegn_gui_bg.wasm
    test -s $out/thegn_gui.js
    runHook postInstall
  '';

  meta = {
    description = "thegn browser client bundle (wasm), served by `thegn serve`";
    homepage = "https://github.com/blakeashleyjr/thegn";
    license = with lib.licenses; [mit asl20];
    platforms = lib.platforms.linux;
  };
}
