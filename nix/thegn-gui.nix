# The native GPU client (`gui/`, binary `thegn-gui`): wgpu + winit, Linux.
#
# Built with crane exactly like `thegn` (nix/package.nix): the ~400 dependency
# crates (wgpu, winit, naga, cosmic-text, tokio, ...) compile in their own
# derivation, so editing `gui/` or the four crates it path-depends on rebuilds
# only the final link, not the graph.
#
# The GUI is a separate cargo workspace living in a SUBDIRECTORY of the repo
# source (`gui/`), with its own Cargo.lock, which crane does not assume. Three
# things make that work:
#   - `postUnpack` moves the build into `gui/` (`sourceRoot`), so cargo, and
#     crane's own `cargo metadata` in its install hook, see the GUI workspace.
#     (A `--manifest-path gui/Cargo.toml` from the repo root builds fine but
#     the install hook then reads the ROOT workspace and fails on its members.)
#     The path dependencies resolve as `../crates/...` inside the same source;
#   - the lock file is handed over explicitly: for vendoring (`cargoVendorDir`)
#     and into the dependency-only dummy source (`extraDummyScript`), which only
#     keeps a Cargo.lock at ITS root. It goes through `builtins.path` so the
#     derivation depends on that one file's content, not on the whole flake
#     source it happens to sit in (which would rebuild every dependency on any
#     edit anywhere).
#
# How the binary finds its libraries (Linux, NixOS):
#   winit and wgpu do not link the window-system or GPU libraries; they dlopen
#   them at run time (libvulkan.so.1, libwayland-client/-cursor, libxkbcommon,
#   libX11/Xcursor/Xi/Xrandr, libxcb, libEGL/libGL for the GL fallback). A plain
#   build therefore has an EMPTY NEEDED list for all of them and fails at run
#   time with "failed to load libvulkan.so.1" unless someone exports
#   LD_LIBRARY_PATH. Two ways to fix that, and this uses the second:
#     1. makeWrapper --prefix LD_LIBRARY_PATH: works, but the variable is
#        inherited by every child process (a terminal client spawns none today,
#        but the next feature will, and a polluted LD_LIBRARY_PATH in a shell
#        breaks unrelated programs);
#     2. DT_RUNPATH on the executable itself: glibc searches it for libraries
#        the executable dlopens, it is not inherited by anything, and the
#        binary stays a plain ELF (no wrapper script, `exec -a` and desktop
#        launchers behave).
#   `patchelf --add-rpath` runs in postFixup because stdenv's own fixup phase
#   shrinks rpaths to the NEEDED set, which would delete exactly these entries.
#   `addDriverRunpath` appends /run/opengl-driver/lib, where NixOS (and
#   non-NixOS nixGL/`nix-gl-host` setups) expose the GPU userspace drivers.
#   The Vulkan LOADER is ours (vulkan-loader, patched by nixpkgs to also search
#   /run/opengl-driver/share/vulkan/icd.d), so ICD discovery needs no
#   VK_ICD_FILENAMES or VK_LAYER_PATH.
#
# glibc: the system driver (Mesa/NVIDIA from /run/opengl-driver) is dlopened
#   INTO this process, so it must be loadable by this package's glibc, which
#   means this package's glibc must be at least as new as the system's. That is
#   why the flake builds it from `nixpkgs-gui` (pinned to the nixpkgs revision
#   of the desktop's system) and not from the TUI's older `nixpkgs` pin.
#
# Fonts: `thegn-gfx` embeds DejaVu (gui/thegn-gfx/fonts) via include_bytes!,
# so the bundled face remains available without host fonts. On Linux,
# cosmic-text's `fontconfig` feature reads the host's font configuration for
# the native font picker; fontconfig is parsed in-process and is not linked as
# a runtime library.
{
  lib,
  craneLib,
  pkg-config,
  addDriverRunpath,
  patchelf,
  vulkan-loader,
  libglvnd,
  wayland,
  libxkbcommon,
  libx11,
  libxcursor,
  libxi,
  libxrandr,
  libxcb,
  # Filtered by nix/gui-source.nix.
  src,
  version,
}: let
  guiLock = builtins.path {
    path = ../gui/Cargo.lock;
    name = "thegn-gui-Cargo.lock";
  };

  # Every library the binary may dlopen. Order is the search order.
  runtimeLibs = [
    vulkan-loader
    wayland
    libxkbcommon
    libx11
    libxcursor
    libxi
    libxrandr
    libxcb
    libglvnd
  ];

  cargoArgs = "--locked -p thegn-gui --bin thegn-gui";

  commonArgs = {
    inherit src;
    pname = "thegn-gui";
    strictDeps = true;
    nativeBuildInputs = [pkg-config];
    # Present for the build (pkg-config / headers) even though the binary only
    # dlopens most of them; see the header for how they are found at run time.
    buildInputs = runtimeLibs;
    cargoVendorDir = craneLib.vendorCargoDeps {cargoLock = guiLock;};
    cargoLock = guiLock;
    extraDummyScript = "cp ${guiLock} $out/gui/Cargo.lock";
    cargoExtraArgs = cargoArgs;
    postUnpack = "sourceRoot=\"$sourceRoot/gui\"";
    doCheck = false;
  };

  # Dependencies only. The version is fixed so a release bump (which changes
  # `version` below) does not invalidate this derivation.
  cargoArtifacts = craneLib.buildDepsOnly (commonArgs
    // {
      version = "deps";
      # No `cargo check` pass: crane runs one to cache metadata for later
      # clippy runs, which this package never does. It would compile the graph
      # a second time.
      buildPhaseCargoCommand = "cargoWithProfile build ${cargoArgs}";
    });
in
  craneLib.buildPackage (commonArgs
    // {
      inherit cargoArtifacts version;
      nativeBuildInputs = [pkg-config patchelf addDriverRunpath];

      postInstall = ''
        install -Dm644 packaging/thegn-gui.desktop $out/share/applications/thegn-gui.desktop
        install -Dm644 packaging/thegn-gui.svg $out/share/icons/hicolor/scalable/apps/thegn-gui.svg

        # Keep the installed launcher contract tied to the package output. A
        # binary-only install can build successfully while leaving desktop
        # environments without a launch entry or its matching icon.
        test -x $out/bin/thegn-gui
        desktop=$out/share/applications/thegn-gui.desktop
        icon=$out/share/icons/hicolor/scalable/apps/thegn-gui.svg
        test -s "$desktop"
        test -s "$icon"
        grep -Fqx 'Exec=thegn-gui %U' "$desktop"
        grep -Fqx 'Icon=thegn-gui' "$desktop"
        grep -Fqx 'StartupWMClass=thegn-gui' "$desktop"
      '';

      postFixup = ''
        patchelf --add-rpath ${lib.makeLibraryPath runtimeLibs} $out/bin/thegn-gui
        addDriverRunpath $out/bin/thegn-gui
      '';

      meta = {
        description = "thegn native GPU client (wgpu + winit)";
        homepage = "https://github.com/blakeashleyjr/thegn";
        license = with lib.licenses; [mit asl20];
        mainProgram = "thegn-gui";
        platforms = lib.platforms.linux;
      };
    })
