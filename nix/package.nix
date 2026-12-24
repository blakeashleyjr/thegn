{
  lib,
  # crane, not rustPlatform: it compiles the dependency tree into its OWN
  # derivation (`cargoArtifacts`), so editing our crates reuses those ~600
  # already-built dependencies. buildRustPackage puts deps and workspace in one
  # derivation, so any source change rebuilt everything — the difference between
  # a ten-minute CI job and an hour one.
  craneLib,
  # Prebuilt dependency artifacts. Passed in (rather than built here) so the
  # stable and dev channels share one dependency build; `dev` is an empty
  # feature that pulls in no extra crates, so the artifacts are identical.
  cargoArtifacts,
  makeWrapper,
  makeDesktopItem,
  alacrittyConfig ? "${src}/config/alacritty.toml",
  # `installShellCompletion` (a setup hook) — used in postInstall to drop the
  # generated bash/zsh/fish scripts into the XDG dirs every shell already
  # searches. `stdenv` is only read for the cross-compilation guard.
  installShellFiles,
  stdenv,
  # pkg-config is used by native build scripts, including ALSA on Linux.
  pkg-config,
  # Native dictation (default feature): whisper.cpp builds with cmake, bindgen
  # needs libclang, and cpal links ALSA on Linux (CoreAudio/Metal on darwin come
  # from the SDK). Must match `cargoCommonArgs` in flake.nix.
  cmake,
  rustPlatform,
  alsa-lib,
  # runtime tools thegn shells out to
  git,
  fzf,
  gum,
  lazygit,
  yazi,
  delta,
  gh,
  gdu,
  coreutils,
  # iroh host reach (`dumbpipe:<ticket>` hosts) and iroh peer share spawn it.
  dumbpipe,
  # Sandbox helper (Linux only): `bwrap` for sandboxed panes and the Lead. Appended to PATH
  # as a FALLBACK (`--suffix`), so a system `bwrap` (which may be a setuid
  # wrapper on hosts without unprivileged user namespaces) still wins.
  bubblewrap,
  # yazi's preview/runtime tools (passed pinned from the flake); injected onto
  # PATH so previews work inside the file-manager drawer.
  yaziDeps ? [],
  # Release channel: "stable" (regular pre-alpha) or "dev". The dev build only
  # flips the compiled-in default channel via the host's `dev` Cargo feature —
  # no extra code — so experimental subsystems (remotes,
  # placement, non-GitHub trackers) are honoured instead of clamped off. It
  # installs as `thegn-dev`/`tg-dev` so it can sit beside a stable install.
  # An installed instance's own channel wins over it; see
  # docs/help/release-channels.md.
  channel ? "stable",
  # Optional static musl bridge (the flake's `thegnMusl`). When set, the
  # wrapper exports THEGN_BRIDGE_BINARY (unless the user already set it) so
  # `bridge_sup::bridge_binary_path` finds the resident provider bridge without
  # an adjacent `thegn-musl`, which would collide with `.#default` in one profile.
  bridge ? null,
  # Defaults to the same allowlisted source the flake passes in, so a bare
  # `callPackage ./nix/package.nix {}` cannot drift from `nix build`.
  src ? import ./source.nix {inherit lib;} ../.,
  # Read the workspace identity by default; the flake passes the same value to
  # every native, dependency-only, and cross derivation.
  version ? (builtins.fromTOML (builtins.readFile ../Cargo.toml)).workspace.package.version,
}: let
  runtimeDeps = [git fzf gum lazygit yazi delta gh gdu coreutils dumbpipe] ++ yaziDeps;
  sandboxDeps = lib.optionals stdenv.hostPlatform.isLinux [bubblewrap];
  sandboxArgs =
    lib.optionalString (sandboxDeps != [])
    " --suffix PATH : ${lib.makeBinPath sandboxDeps}";
  isDev = channel == "dev";
  bridgeArgs =
    lib.optionalString (bridge != null)
    " --set-default THEGN_BRIDGE_BINARY ${bridge}/bin/thegn";
  # The dev build coexists with a stable install under distinct names.
  binName =
    if isDev
    then "thegn-dev"
    else "thegn";
  aliasName =
    if isDev
    then "tg-dev"
    else "tg";
  desktopItem = makeDesktopItem {
    name = binName;
    desktopName =
      if isDev
      then "thegn (dev channel)"
      else "thegn";
    genericName = "Git Worktree IDE";
    comment = "Terminal-native git-worktree IDE";
    exec = "${binName}-standalone";
    icon = "thegn";
    terminal = false;
    categories = ["Development"];
    startupWMClass = binName;
  };
in
  craneLib.buildPackage {
    pname = binName;
    inherit version;

    inherit src cargoArtifacts;
    THEGN_RELEASE_BUILD = "1";

    # Build ONLY the user-facing binary, with the `dev` Cargo feature flipping
    # the compiled-in default channel. Without the scoping cargo builds every
    # bin in the workspace, which both wastes time and shipped `fake_lsp` — an
    # LSP test fixture reached in tests via `CARGO_BIN_EXE_fake_lsp` — straight
    # onto the PATH of anyone who ran `nix profile install`. Matches what
    # release.yml builds.
    cargoExtraArgs =
      "-p thegn-host --bin thegn --features iroh"
      + lib.optionalString isDev " --features dev";

    nativeBuildInputs = [makeWrapper pkg-config installShellFiles cmake rustPlatform.bindgenHook];
    buildInputs = lib.optionals stdenv.hostPlatform.isLinux [alsa-lib];
    dontUseCmakeConfigure = true;

    # rusqlite is vendored with the `bundled` feature → no system sqlite needed.

    # The host's PTY/pane tests spawn a real `/bin/sh` on a pseudo-terminal,
    # which the hermetic Nix sandbox has neither — they pass under `just test`
    # (and `just ci` gates on test + coverage + smoke before this build). So the
    # package build itself just compiles + installs.
    doCheck = false;

    postInstall = ''
      # cargo installs the binary as `thegn`; the dev channel renames it so a
      # dev build can sit beside a stable one (thegn-dev / tg-dev).
      ${lib.optionalString isDev "mv $out/bin/thegn $out/bin/${binName}"}

      # The native host is the user-facing program, with a short alias.
      ln -s ${binName} $out/bin/${aliasName}

      ${lib.optionalString (!isDev) ''
        mv $out/bin/thegn $out/bin/thegn-real
        substitute ${../scripts/stable-launch.sh} $out/bin/thegn --subst-var-by THEGN_REAL_BIN $out/bin/thegn-real
        chmod 755 $out/bin/thegn
      ''}

      install -Dm644 ${src}/LICENSE-MIT $out/share/licenses/${binName}/LICENSE-MIT
      install -Dm644 ${src}/LICENSE-APACHE $out/share/licenses/${binName}/LICENSE-APACHE

      # Expose the pinned yazi under a thegn-private name for the file drawer.
      ln -s ${yazi}/bin/yazi $out/bin/thegn-yazi

      ${lib.optionalString stdenv.hostPlatform.isLinux ''
        install -Dm644 ${alacrittyConfig} $out/share/thegn/alacritty.toml
        install -Dm644 ${src}/config/thegn.svg $out/share/icons/hicolor/scalable/apps/thegn.svg
        substitute ${./thegn-standalone.sh} $out/bin/${binName}-standalone --subst-var-by out $out --subst-var-by bin ${binName}
        chmod 755 $out/bin/${binName}-standalone
        install -Dm644 ${desktopItem}/share/applications/${binName}.desktop -t $out/share/applications
      ''}

      # Shell completions. The PACKAGER owns delivery: an install gives working
      # `${binName}` and `${aliasName}` completions in bash/zsh/fish with no
      # rc-file edit and no `eval "$(… completions zsh)"` at shell startup —
      # which would cost a config+DB-loading process spawn in every pane thegn
      # itself opens. Generated from the binary we just built, so the scripts
      # cannot drift from the CLI tree.
      #
      # Ordering is load-bearing, both ways:
      #   - AFTER the ${aliasName} symlink, because the generator names the
      #     script from argv[0]; running the binary through the symlink is the
      #     only supported way to ask for the alias' script.
      #   - BEFORE wrapProgram, because wrapping moves the real binary aside and
      #     replaces $out/bin/${binName} with a shell wrapper. Generating from
      #     the plain binary needs none of the wrapped PATH.
      #
      # bash/zsh/fish only: installShellCompletion has no elvish/PowerShell
      # destination and neither shell has a standard Nix install dir. Those two
      # stay a manual `${binName} completions <shell>` (see docs/cli.md).
      #
      # Skipped under cross-compilation — the just-built binary cannot run in
      # the sandbox, and the package must still build without completions.
      ${lib.optionalString (stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
        # `completions` dispatches through run_subcommand, which loads the
        # layered config and merges DB hosts — i.e. it OPENS THE SQLITE STATE DB
        # — before it reaches the generator. HOME is /homeless-shelter in the
        # sandbox, so point the whole XDG surface at scratch and skip the brand
        # migration pass.
        export HOME="$TMPDIR"
        export XDG_STATE_HOME="$TMPDIR/state"
        export XDG_CONFIG_HOME="$TMPDIR/config"
        export THEGN_NO_MIGRATE=1
        unset THEGN_LOG

        # Written to files rather than piped through `<(…)`: process
        # substitution hides the generator's exit status, which would install a
        # truncated script as a silent success.
        for name in ${binName} ${aliasName}; do
          for sh in bash zsh fish; do
            "$out/bin/$name" completions "$sh" > "$TMPDIR/$name.$sh"
          done
          installShellCompletion --cmd "$name" \
            --bash "$TMPDIR/$name.bash" \
            --zsh "$TMPDIR/$name.zsh" \
            --fish "$TMPDIR/$name.fish"
        done
      ''}

      # Wrap the binary so it finds the pinned yazi + the tools it shells out to
      # (git/lazygit/delta/gh/gdu) regardless of the user's PATH.
      wrapProgram $out/bin/${binName} \
        --set THEGN_YAZI_BIN ${yazi}/bin/yazi \
        --prefix PATH : ${lib.makeBinPath runtimeDeps}${sandboxArgs}${bridgeArgs}
    '';

    meta = {
      description =
        "Terminal-native git-worktree IDE"
        + lib.optionalString isDev " (dev channel: experimental features enabled)";
      mainProgram = binName;
      license = with lib.licenses; [mit asl20];
      platforms = lib.platforms.linux ++ lib.platforms.darwin;
    };
  }
