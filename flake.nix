{
  description = "thegn — terminal-native git-worktree IDE";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay.url = "github:oxalica/rust-overlay";
    rust-overlay.inputs.nixpkgs.follows = "nixpkgs";
    # The pinned yazi thegn drives for its bottom file-manager drawer, on its
    # OWN nixpkgs input so thegn bundles a specific yazi (+ its preview tools)
    # independent of the user's system and of the main `nixpkgs`. Bump it
    # deliberately with `nix flake update nixpkgs-yazi`.
    nixpkgs-yazi.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    # The nixpkgs the native GUI (`.#thegn-gui`, nix/thegn-gui.nix) is built from,
    # pinned to the revision of the desktop's NixOS system (ws-3:
    # 26.11.20261106.4fe25e1) and NOT to the `nixpkgs` above. wgpu loads the GPU
    # driver from /run/opengl-driver INTO the GUI process, so that driver
    # (built against the system's glibc) must be loadable by the GUI's glibc;
    # a GUI on this flake's older `nixpkgs` (glibc 2.42) dies loading a system
    # Mesa built against 2.44 ("GLIBC_2.44 not found"). Also means the GUI's
    # wayland/libxkbcommon/vulkan-loader closure is already in his store.
    # Move it with the system: `nix flake update nixpkgs-gui --override-input
    # nixpkgs-gui github:NixOS/nixpkgs/<system rev>`. Independent of every
    # other input, so it never rebuilds the TUI.
    nixpkgs-gui.url = "github:NixOS/nixpkgs/4fe25e12eb9f4c744966dd3de5a05246cf098601";
    # Splits dependency compilation into its own derivation, so a change to our
    # own crates reuses the ~600 already-compiled dependencies instead of
    # rebuilding them. With plain `buildRustPackage` everything lives in one
    # derivation, so touching a single line recompiles the entire tree.
    crane.url = "github:ipetkov/crane";
    # The muse e2e harness (`just e2e`) and interactive TUI driver (`muse
    # session` / `muse mcp`). Pinned as a non-flake source and built with the
    # same rust toolchain so `nix develop` and CI run an identical, reproducible
    # muse. Bump deliberately with `nix flake update muse` — the specs require
    # the `feat/agent-session` line (--ci/--artifacts/--case-timeout-ms,
    # `space` key name, kitty/modifyOtherKeys encoding).
    muse = {
      url = "github:blakeashleyjr/muse/14842037b3b14a72beee16c0e9d323342e9fe006";
      flake = false;
    };
    # The pre-commit/pre-push git hooks (`preCommit` below) — the tiered gate
    # that keeps commits cheap and stops broken code leaving the machine.
    #
    # This used to be wired through devenv (`devenv.nix`, deleted), which is a
    # wrapper around THIS SAME project. Consuming it directly is what collapsed
    # the repo back to ONE dev shell: devenv carried its own nixpkgs lock (~6
    # weeks off the flake's) and its own `languages.rust` toolchain (no
    # llvm-tools-preview, no cross rust-std), so the shell a contributor landed
    # in via `.envrc` could not run `just coverage` or `just check-cross`, and
    # the rustfmt gating a commit was a different build from the one `nix fmt`
    # ran. Every CI job runs `nix develop --command just <gate>`, so the flake
    # is the only environment that can be authoritative. Keep it that way — a
    # second shell definition re-opens all of it.
    git-hooks.url = "github:cachix/git-hooks.nix";
    git-hooks.inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs = {
    self,
    nixpkgs,
    flake-utils,
    rust-overlay,
    nixpkgs-yazi,
    nixpkgs-gui,
    crane,
    muse,
    git-hooks,
  }:
  # NOT `eachDefaultSystem`: that set still carries `x86_64-darwin`, which the
  # pinned nixpkgs has dropped ("Nixpkgs 26.11 has dropped support for
  # x86_64-darwin"), so every Intel-mac attribute throws on evaluation and takes
  # `nix flake show` / `nix flake check` down with it. Apple silicon only —
  # CONTRIBUTING's macOS notes say the same thing to contributors.
    flake-utils.lib.eachSystem ["x86_64-linux" "aarch64-linux" "aarch64-darwin"] (system: let
      pkgs = import nixpkgs {
        inherit system;
        overlays = [(import rust-overlay)];
      };
      # Same nixpkgs but permitting the (unfree) Claude Code CLI — scoped to the
      # sandbox base image only, so the dev shell / everything else stays free.
      imagePkgs = import nixpkgs {
        inherit system;
        overlays = [(import rust-overlay)];
        config.allowUnfreePredicate = pkg: builtins.elem (pkgs.lib.getName pkg) ["claude-code"];
      };
      # Android SDK/NDK (Google's unfree licence), enabled only in the mobile
      # shell. Names match androidenv's derivations in the locked nixpkgs.
      androidNdkVersion = "28.2.13676358";
      androidPlatformVersion = "36";
      androidBuildToolsVersion = "36.0.0";
      androidUnfreeNames = [
        "androidsdk"
        "android-sdk-platform-tools"
        "android-sdk-tools"
        "android-sdk-build-tools"
        "android-sdk-platforms"
        "android-sdk-ndk"
        "cmdline-tools"
        "platform-tools"
        "build-tools"
        "platforms"
        "ndk"
        "tools"
        "cmake"
      ];
      androidSupported = system == "x86_64-linux" || system == "aarch64-darwin";
      androidPkgs = import nixpkgs {
        inherit system;
        overlays = [(import rust-overlay)];
        config.android_sdk.accept_license = true;
        config.allowUnfreePredicate = pkg: builtins.elem (pkgs.lib.getName pkg) androidUnfreeNames;
      };
      androidComposition = androidPkgs.androidenv.composeAndroidPackages {
        platformVersions = [androidPlatformVersion];
        buildToolsVersions = [androidBuildToolsVersion];
        cmdLineToolsVersion = "19.0";
        includeNDK = true;
        ndkVersions = [androidNdkVersion];
        includeEmulator = false;
        includeSystemImages = false;
        includeSources = false;
      };
      androidSdk = androidComposition.androidsdk;
      androidSdkRoot = "${androidSdk}/libexec/android-sdk";
      androidAapt2 = "${androidSdkRoot}/build-tools/${androidBuildToolsVersion}/aapt2";
      # One Rust version for Nix and rustup (release.yml): rust-toolchain.toml's channel.
      rustChannel = (builtins.fromTOML (builtins.readFile ./rust-toolchain.toml)).toolchain.channel;
      rustStable = pkgs.rust-bin.stable.${rustChannel};
      # Formatter binaries that treefmt.toml references. Bundled together so the
      # `formatter` wrapper, `checks.formatting` AND the treefmt git hook
      # (`preCommit` below) all use identical versions. This list is the single
      # source: the hook used to carry its own copy in devenv.nix, off a
      # different nixpkgs, which is how `nix fmt` ended up running rustfmt
      # 1.96.1 while the commit hook that gated it ran 1.97.1.
      fmtPackages = with pkgs; [
        # Use pkgs.rustfmt (not rustToolchain) so the formatter version tracks
        # nixpkgs-unstable, independent of the rust-overlay pin.
        rustfmt
        alejandra
        shfmt
        taplo
        yamlfmt
        prettier
      ];
      # `nix fmt` wrapper: reads treefmt.toml from the source tree, with all
      # formatter binaries pre-wired onto PATH.
      treefmtWrapper = pkgs.writeShellScriptBin "treefmt" ''
        export PATH="${pkgs.lib.makeBinPath fmtPackages}:$PATH"
        exec ${pkgs.treefmt}/bin/treefmt \
          --config-file="$(${pkgs.git}/bin/git rev-parse --show-toplevel)/treefmt.toml" \
          "$@"
      '';
      # The pinned yazi + its preview/runtime tools, from `nixpkgs-yazi` so the
      # exact versions are frozen in flake.lock independently of the main nixpkgs.
      # thegn drives THIS yazi for the file-manager drawer (a private binary
      # via THEGN_YAZI_BIN + a private YAZI_CONFIG_HOME), never the system one.
      yaziPkgs = import nixpkgs-yazi {inherit system;};
      yaziPinned = yaziPkgs.yazi;
      # yazi's preview/runtime deps (fzf + zoxide are already in runtimeDeps).
      # `poppler-utils` (pdftoppm/pdftotext) is selected by attrpath — its hyphen
      # makes it unusable as a bare identifier inside `with`.
      # `unar` is Linux-only here: on aarch64-darwin it fails to link (the
      # cctools `ld` dies with a Trace/BPT trap building XADMaster's `lsar`),
      # and because it is a devShell input that break took the WHOLE dev shell
      # with it — `nix develop` was unenterable on Apple silicon over an
      # optional archive-preview helper. Gate it rather than pin/patch it:
      # without it yazi loses archive previews and nothing else changes.
      yaziDeps =
        (with yaziPkgs; [
          file
          ffmpegthumbnailer
          jq
          fd
          ripgrep
          imagemagick
        ])
        ++ pkgs.lib.optionals pkgs.stdenv.isLinux [yaziPkgs.unar]
        ++ [yaziPkgs.poppler-utils];
      # Allowlisted build source — see nix/source.nix for why it is an
      # allowlist and what has to be on it.
      rootSrc = import ./nix/source.nix {inherit (pkgs) lib;} ./.;
      # Package source plus the test-only include roots; only for checks that
      # compile tests.
      testSrc =
        import ./nix/source.nix {
          inherit (pkgs) lib;
          withTests = true;
        }
        ./.;
      # The package source is just the filtered repo. This used to splice
      # private `apps/*` submodules in (local flake `self` sources carry only
      # gitlinks), which made the flake unevaluable for anyone without access to
      # those repos and broke `nix profile install github:…/thegn`. Nothing in
      # the workspace depends on them; the submodules are gone. Keep it that way.
      thegnSrc = rootSrc;
      # Cargo.toml is the authoritative Thegn release identity.
      cargoVersion = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
      cargoLicense = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.license;
      # crane, pinned to the same toolchain everything else uses.
      craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
      # The dependency tree, compiled ONCE into its own store path. Both channels
      # reuse it, and — the point of the exercise — so does every later build
      # whose Cargo.lock is unchanged: editing our own crates no longer
      # recompiles ~600 dependencies. Must be built from the same args as the
      # package below or cargo invalidates the artifacts.
      cargoCommonArgs = {
        src = thegnSrc;
        pname = "thegn";
        version = cargoVersion;
        # Must match nix/package.nix: native dictation is a default feature.
        nativeBuildInputs = [pkgs.pkg-config pkgs.cmake pkgs.rustPlatform.bindgenHook];
        buildInputs = pkgs.lib.optionals pkgs.stdenv.isLinux [pkgs.alsa-lib];
        dontUseCmakeConfigure = true;
        cargoExtraArgs = "-p thegn-host --bin thegn --features iroh";
        doCheck = false;
      };
      cargoArtifacts = craneLib.buildDepsOnly cargoCommonArgs;
      thegn = pkgs.callPackage ./nix/package.nix {
        src = thegnSrc;
        yazi = yaziPinned;
        inherit yaziDeps craneLib cargoArtifacts;
        version = cargoVersion;
      };

      # The dev release channel (`nix build .#dev`): same source, built with the
      # host `dev` Cargo feature so experimental subsystems (remotes, AI/proxy,
      # placement, non-GitHub trackers) are enabled instead of clamped off. Installs as `thegn-dev`/`tg-dev`, so it coexists with a stable
      # install. `THEGN_CHANNEL=stable` still forces this binary to stable.
      # On x86_64-linux the wrapper points THEGN_BRIDGE_BINARY at the musl
      # bridge (`thegnMusl`), the provider bridge this channel enables;
      # elsewhere there is no bridge build.
      thegnDev = pkgs.callPackage ./nix/package.nix {
        src = thegnSrc;
        yazi = yaziPinned;
        inherit yaziDeps craneLib cargoArtifacts;
        version = cargoVersion;
        channel = "dev";
        bridge =
          if system == "x86_64-linux"
          then thegnMusl
          else null;
      };

      # The native GPU client (gui/, see nix/thegn-gui.nix). Its own nixpkgs
      # (`nixpkgs-gui`, see the input) and its own source filter
      # (nix/gui-source.nix), so a GUI edit never rebuilds `thegn` and a TUI-only
      # edit never rebuilds the GUI. Deliberately NOT in `checks` or any devShell.
      guiPkgs = import nixpkgs-gui {
        inherit system;
        overlays = [(import rust-overlay)];
      };
      guiCraneLib = (crane.mkLib guiPkgs).overrideToolchain guiPkgs.rust-bin.stable.${rustChannel}.minimal;
      thegnGui = guiPkgs.callPackage ./nix/thegn-gui.nix {
        craneLib = guiCraneLib;
        src = import ./nix/gui-source.nix {inherit (pkgs) lib;} ./.;
        version = (builtins.fromTOML (builtins.readFile ./gui/Cargo.toml)).workspace.package.version;
      };

      # The OpenSpec CLI thegn uses for spec-driven development of itself.
      # A hermetic, pinned build (see nix/openspec.nix) — no global npm install,
      # telemetry off — shared by the dev shell and `just openspec*`.
      openspec = pkgs.callPackage ./nix/openspec.nix {};

      # One rust-overlay toolchain (clippy/rustfmt/rust-analyzer included).
      rustToolchain = rustStable.default.override {
        # llvm-tools for `cargo llvm-cov` (just coverage). rust-src is NOT in the
        # `default` profile, and without it rust-analyzer has no stdlib sources
        # (no std go-to-definition, no completions inside core/alloc) — devenv's
        # `languages.rust` used to supply it via RUST_SRC_PATH, so it has to be
        # declared here now that the flake shell is the only one.
        extensions = ["llvm-tools-preview" "rust-src"];
        # macOS + Windows targets for `just check-cross`: the metrics + media
        # crates are C-dep-free leaves, so `cargo check --target` typechecks the
        # per-OS code (sysinfo/battery; MPRIS/SMTC/mpv/AppleScript players) on
        # this Linux box without a cross C toolchain (check never links). The
        # `windows` crate cross-checks fine on -gnu. MSVC rust-std is also for
        # `just gui-ci`'s compile-only Windows check.
        # This is the cross-platform regression gate.
        # wasm32 is for `just check-wasm`: the crates shared with the graphical
        # client (thegn-proto, …) must typecheck for a browser.
        # aarch64-linux-android is for `just check-android`: a check only, so
        # no NDK is needed (the checked crates are C-free).
        targets = [
          "aarch64-apple-darwin"
          "x86_64-pc-windows-gnu"
          "x86_64-pc-windows-msvc"
          "wasm32-unknown-unknown"
          "aarch64-linux-android"
        ];
      };
      # Trimmed Linux-only toolchain for the `sprite-full` devShell. Same stable
      # rustc/cargo/clippy/rustfmt/llvm-tools COMPONENTS as `rustToolchain` (so
      # they share cache paths — a `sprite-full` fetch reuses `.#default`'s toolchain
      # store paths) but from the `minimal` profile, so it drops `rust-docs` AND the
      # darwin/windows cross-target `rust-std` sets — dead weight on a Linux sprite
      # that bloat the closure (both cross `rust-std` sets + docs were in the
      # from-scratch "wall of text"). `just check-cross` can't run on a sprite as a
      # result — by design.
      # The MSRV toolchain (`rust-version` in Cargo.toml), exposed as `cargo-1.96`
      # so `just check-msrv` is hermetic: no rustup, no network. `minimal` keeps
      # the closure small (it only needs to typecheck). Bump both together.
      msrvRustToolchain = pkgs.rust-bin.stable."1.96.0".minimal;
      msrvCargo = pkgs.writeShellScriptBin "cargo-1.96" ''
        exec ${msrvRustToolchain}/bin/cargo "$@"
      '';
      # Native dictation (cpal + whisper.cpp) ships in the default `thegn`
      # package and the dev/CI shells. The static remote bridge below builds with
      # `--no-default-features` and never links it. whisper-rs-sys needs cmake and
      # libclang (bindgen; the shells set LIBCLANG_PATH, packages use bindgenHook).
      voiceNativeInputs =
        [pkgs.cmake pkgs.pkg-config]
        ++ pkgs.lib.optionals pkgs.stdenv.isLinux [pkgs.alsa-lib];
      spriteRustToolchain = rustStable.minimal.override {
        extensions = ["clippy" "rustfmt" "llvm-tools-preview"];
      };
      # Android targets for the dedicated mobile devShell. Only the aarch64
      # rust-std is also in the default shell (for `just check-android`);
      # x86_64-android and the SDK/NDK stay here in `mobile`.
      mobileRustToolchain = rustStable.minimal.override {
        targets = [
          "aarch64-linux-android"
          "x86_64-linux-android"
        ];
      };
      # The muse e2e harness, built from the pinned source with the same stable
      # toolchain. Pure-Rust (no system libs / git deps), so a vendored
      # `cargoLock.lockFile` build needs no cargoHash.
      musePlatform = pkgs.makeRustPlatform {
        cargo = rustToolchain;
        rustc = rustToolchain;
      };
      musePkg = musePlatform.buildRustPackage {
        pname = "muse";
        version = "0.1.0";
        src = muse;
        cargoLock.lockFile = "${muse}/Cargo.lock";
        cargoBuildFlags = ["-p" "muse-cli"];
        # The harness's own conformance tests aren't relevant to building the bin.
        doCheck = false;
      };

      # Static x86_64-linux-musl `thegn` — the resident bridge agent pushed into
      # Firecracker provider envs (Sprites). Self-contained (musl libc + bundled
      # sqlite + rustls TLS — no openssl), so it runs in a bare microVM. Built via
      # the cross stdenv's musl cc with +crt-static; a bare binary (no yazi/git
      # PATH wrapping — the bridge only speaks the stdio protocol on stdin/stdout).
      muslTarget = "x86_64-unknown-linux-musl";
      muslCross = pkgs.pkgsCross.musl64;
      # Keep the bridge toolchain minimal while matching the pinned Rust
      # channel used by the rest of this flake.
      rustMusl = rustStable.minimal.override {
        targets = [muslTarget];
      };
      # Crane keeps musl dependencies in their own derivation, so crate edits
      # reuse them instead of recompiling the full dependency tree.
      muslCraneLib = (crane.mkLib pkgs).overrideToolchain rustMusl;
      muslCc = "${muslCross.stdenv.cc}/bin/${muslCross.stdenv.cc.targetPrefix}cc";
      # Keep compilation inputs identical for deps and package so Cargo can
      # reuse the dependency artifacts.
      muslCommonArgs = {
        src = thegnSrc;
        pname = "thegn-musl";
        version = cargoVersion;
        CARGO_BUILD_TARGET = muslTarget;
        cargoExtraArgs = "-p thegn-host --bin thegn --no-default-features --target ${muslTarget}";
        CARGO_BUILD_RUSTFLAGS = "-C target-feature=+crt-static";
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = muslCc;
        CC_x86_64_unknown_linux_musl = muslCc;
        LIBSQLITE3_SYS_USE_PKG_CONFIG = "0";
        nativeBuildInputs = [muslCross.stdenv.cc];
        doCheck = false;
      };
      muslCargoArtifacts = muslCraneLib.buildDepsOnly muslCommonArgs;
      thegnMusl = muslCraneLib.buildPackage (muslCommonArgs
        // {
          version = cargoVersion;
          cargoArtifacts = muslCargoArtifacts;
          # Install from the cross target dir, not target/release.
          installPhaseCommand = ''
            mkdir -p $out/bin
            cp target/${muslTarget}/release/thegn $out/bin/thegn
            install -Dm644 ${thegnSrc}/LICENSE-MIT $out/share/licenses/thegn-musl/LICENSE-MIT
            install -Dm644 ${thegnSrc}/LICENSE-APACHE $out/share/licenses/thegn-musl/LICENSE-APACHE
          '';
          meta.license = with pkgs.lib.licenses; [mit asl20];
        });

      # Host-neutral Linux server image. The server image is x86_64 because its
      # bundled static worker (`thegn-musl`) targets x86_64 Linux.
      # The browser client bundle (wasm + page). Built from the host `pkgs` with
      # the stable toolchain that already carries the wasm32 target; the
      # wasm-bindgen CLI is pinned to the version in gui/Cargo.lock (0.2.130)
      # (nixpkgs carries it as its own attribute at the locked revision), and
      # nix/thegn-web.nix's build.sh refuses any other.
      thegnWeb = pkgs.callPackage ./nix/thegn-web.nix {
        inherit rustToolchain;
        wasm-bindgen-cli = pkgs.wasm-bindgen-cli_0_2_130;
        src =
          import ./nix/gui-source.nix {
            inherit (pkgs) lib;
            withWeb = true;
          }
          ./.;
        version = cargoVersion;
      };

      thegnServerImage = import ./nix/thegn-server-image.nix {
        inherit pkgs thegn thegnMusl thegnWeb;
        version = cargoVersion;
      };

      # `nix build .#default` / `nix profile install .#default` ships the host
      # `thegn` AND — on x86_64-linux — the static-musl `thegn-musl` bridge beside
      # it, so `bridge_sup::bridge_binary_path()` auto-discovers the bridge from ANY
      # install location (not just a dev symlink that happens to resolve into the
      # build tree, where `just bridge` drops it). Without an adjacent bridge,
      # host_cache/revtunnel silently no-op and sprites build the devShell from
      # source. Gated to x86_64-linux: the bridge is an x86_64-linux-musl artifact
      # (sprites are x86_64-linux, driven from an x86_64-linux host); cross-building
      # it from darwin/aarch64 isn't supported.
      defaultPkg =
        if system == "x86_64-linux"
        then
          thegn.overrideAttrs (old: {
            postInstall =
              (old.postInstall or "")
              + ''
                install -Dm755 ${thegnMusl}/bin/thegn $out/bin/thegn-musl
              '';
          })
        else thegn;

      # A self-contained launch path for users who want the known terminal/font
      # composition without changing their system font or terminal setup. The
      # launcher still executes the stable wrapped `thegn` package, so it
      # inherits the same pinned runtime tools and channel clamp as `.#default`.
      batteries = import ./nix/batteries.nix {
        inherit pkgs thegn;
        context = "development";
        alacrittyProfile = "${rootSrc}/config/alacritty.toml";
        alacritty = pkgs.alacritty;
        firaCodeNerdFont = pkgs.nerd-fonts.fira-code;
      };

      # mingw-w64 cross C toolchain for `just check-cross`'s whole-workspace
      # windows-gnu leg. `cargo check` still runs build scripts, and ring plus
      # bundled SQLite compile C, so without a cross cc those checks fail.
      #
      # This used to live ONLY in devenv.nix, which meant `just check-cross`
      # passed in a devenv shell and failed under a bare `nix develop` — exactly
      # what CI runs (`nix develop --command just check-cross`), so the gate broke
      # the moment it moved to a runner without devenv (`704eee77`). There is now
      # one shell, so there is nothing left to keep in sync.
      #
      # The compilers are exported on every system: `just release-gate` runs on a
      # Mac too, and `just check-host-cross` there needs them to typecheck
      # thegn-host for Windows. cache.nixos.org carries the aarch64-darwin build.
      #
      # The Linux-only lines are what LINKING (not checking) for windows-gnu
      # needs, i.e. `cargo test --target x86_64-pc-windows-gnu` /
      # `just test-windows-wine`; `cargo check` never reaches either step:
      #   - the `windows-*` crates use raw-dylib, and rustc builds those import
      #     libs by running `x86_64-w64-mingw32-dlltool` from PATH. The prefixed
      #     binutils live beside the cross cc; every name there is target-
      #     prefixed, so PATH-prepending them shadows nothing native.
      #   - Rust's windows-gnu std links `-l:libpthread.a` (winpthreads), which
      #     the nixpkgs mingw cc does not put on its search path.
      mingwCrossEnv =
        ''
          export CC_x86_64_pc_windows_gnu="${pkgs.pkgsCross.mingwW64.stdenv.cc}/bin/x86_64-w64-mingw32-cc"
          export CXX_x86_64_pc_windows_gnu="${pkgs.pkgsCross.mingwW64.stdenv.cc}/bin/x86_64-w64-mingw32-c++"
          export AR_x86_64_pc_windows_gnu="${pkgs.pkgsCross.mingwW64.stdenv.cc}/bin/x86_64-w64-mingw32-ar"
        ''
        + pkgs.lib.optionalString pkgs.stdenv.isLinux ''
          export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER="${pkgs.pkgsCross.mingwW64.stdenv.cc}/bin/x86_64-w64-mingw32-cc"
          export PATH="${pkgs.pkgsCross.mingwW64.stdenv.cc}/bin:$PATH"
          export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-L native=${pkgs.pkgsCross.mingwW64.windows.pthreads}/lib"
        '';

      # ── git hooks ────────────────────────────────────────────────────────────
      # The tiered local gate. Generates the pre-commit config in the Nix store
      # and provides the prek stubs. Hook installation is explicit:
      # `install.enable = false` prevents shell entry from mutating `.git/hooks`.
      # Ported from devenv.nix — same upstream module, one nixpkgs.
      #
      # NOT exposed in `checks`: git-hooks.nix's `run` derivation copies the whole
      # source tree, which is exactly the rebuild-on-any-file-change cost
      # nix/source.nix exists to prevent, and the pre-push hooks (clippy, `just
      # test`, `just smoke`) can't run in a network-less sandboxed build anyway.
      # `just ci` gates via `nix-build` (= `nix build .#thegn-nobridge`).
      preCommit = git-hooks.lib.${system}.run {
        src = ./.;
        # Keep the generated config and hook tools, but never let shell entry
        # rewrite the repository's shared .git/hooks directory. Install the
        # generated hooks explicitly with `prek install` after reviewing them.
        install.enable = false;
        # prek, not the Python `pre-commit` (which is the module's default and
        # what upstream now recommends migrating off). devenv selected prek, the
        # generated hook config uses prek, and PREK_ALLOW_NO_CONFIG in
        # `hookExtras` / crates/thegn-core/src/sandbox.rs only means anything to
        # prek — so this keeps the hooks byte-comparable across the migration.
        package = pkgs.prek;
        # cargo/clippy come from `rustToolchain`, not nixpkgs. devenv got them
        # from `languages.rust` — a different toolchain from the one the shell
        # built with, so the hook's clippy disagreed with `just lint`'s.
        tools = {
          cargo = rustToolchain;
          clippy = rustToolchain;
          inherit (pkgs) rustfmt;
        };

        # Run the suite on merges too, not just plain commits. A clean auto-merge
        # of two individually-valid branches can produce a semantically broken
        # tree (e.g. one branch changes a fn signature while another adds a
        # now-stale call site — different files, so no text conflict, so the merge
        # succeeds). `git merge` fires `pre-merge-commit`, NOT `pre-commit`, so
        # without this the merge result is never linted. Listing pre-merge-commit
        # is also what makes the module install that hook.
        default_stages = ["pre-commit" "pre-merge-commit"];

        hooks = {
          "00-pre-push-notice" = {
            enable = true;
            name = "pre-push notice (local checks)";
            entry = "echo 'thegn pre-push: running local workspace clippy, full tests, and smoke checks; this may take several minutes'";
            language = "system";
            pass_filenames = false;
            stages = ["pre-push"];
          };

          # formatting — delegate ALL formatters to treefmt via treefmt.toml, the
          # single formatter config shared with `nix fmt` (the flake formatter).
          # `fmtPackages` is that shared list, so the hook and `nix fmt` cannot
          # drift in formatter versions.
          treefmt = {
            enable = true;
            settings.formatters = fmtPackages;
            # ALSO on pre-push, unlike the other cheap staged-file hooks. Until
            # this was added, `pre-commit` was the ONLY point that checked
            # formatting anywhere, and it is the most bypassable one: inside a
            # sandbox with a read-only $HOME, prek cannot create its cache, the
            # hook dies with "Permission denied" (a message about caches, not
            # about code), and the documented fallback is `--no-verify` — see
            # build_cache.rs's `inject_cache_mounts`. One such bypass used to be
            # permanent: pre-push runs clippy/test/smoke and none of them look at
            # formatting, the fold path runs no git hooks at all, and remote CI
            # is dispatch-only. Thirteen files had drifted that way. treefmt is
            # the cheap hook (no compile), so re-running it on the tier that
            # already spends minutes on clippy + test costs effectively nothing
            # and turns a silent bypass into a caught one.
            stages = ["pre-commit" "pre-merge-commit" "pre-push"];
          };

          # linters — these are checks, not formatters, so they stay separate
          # hooks. shellcheck/yamllint are cheap + staged-file, so they stay on
          # pre-commit. clippy compiles the whole workspace, so it moves to
          # pre-push (see the tiering note below).
          clippy = {
            enable = true;
            stages = ["pre-push"];
            # `--offline` is the module's default but NOT what this repo ran
            # under devenv, and it makes the gate fail for a network reason
            # (unfetched registry entry) right after a dependency is added.
            # `just lint` / CI run plain `cargo clippy`, so match them.
            settings.offline = false;
            # Same pass as `just lint` (`cargo clippy --workspace --all-targets
            # -- -D warnings`). Without --all-targets the hook checked lib/bin
            # only, so dev-dep feature unification (e.g. thegn-host's tokio
            # test-util) gave it a different feature set from lint's: its
            # artifacts could not be reused, and it missed test-cfg breakage.
            # The module's denyWarnings default is false; lint denies.
            # test/nix_metadata_test.py pins both (THE-4345).
            settings.extraArgs = "--workspace --all-targets";
            settings.denyWarnings = true;
          };
          shellcheck.enable = true;
          yamllint.enable = true;

          # Lane scratch must never be committed (THE-4278). `/.lane/` is in
          # .gitignore, but ignore rules do not cover force-added or already-tracked
          # paths. HUNT2-sec-core-6 re-added scratch that way (a9ac64d9a4,
          # c9190eac84). `just ratchets` (and so `just lint`) runs the same script because the fold path
          # runs no git hooks.
          no-lane-scratch = {
            enable = true;
            name = "no tracked .lane/ scratch";
            entry = "bash scripts/check-no-lane-scratch.sh";
            language = "system";
            pass_filenames = false;
            always_run = true;
            stages = ["pre-commit" "pre-merge-commit"];
          };

          # ── Tiered gates ────────────────────────────────────────────────────
          # pre-commit stays CHEAP (formatting + shell/yaml lint) so commits are
          # near-instant. The correctness gates — clippy, the full test suite, and
          # smoke — run on pre-push (before code leaves the machine) and in CI via
          # `just ci`. This defers the semantic-merge check (a stale call site
          # across a clean auto-merge) from merge time to push time; it is still
          # caught before the merge is pushed, and always by CI.
          #
          # Coverage (`cargo llvm-cov`) is NOT on pre-push: it is an instrumented
          # full recompile into a separate target dir (the single heaviest gate)
          # and CI re-runs it anyway. It stays a CI-only gate via `just ci`. Run
          # it locally on demand with `just coverage` before opening a PR.
          #
          # git hooks run with GIT_DIR and GIT_INDEX_FILE set. This leaks into the
          # git subprocesses spawned by `cargo test`, causing spurious failures in
          # repository manipulation tests. Strip them via `env -u` so tests run in
          # a clean git environment. Likewise drop THEGN_SANDBOX: committing from a
          # shell running inside a live thegn bwrap sandbox leaks the =1 marker
          # into the runner and false-fails the sandbox argv tests.
          #
          # The same reasoning covers the instance identity a dev pane exports:
          # THEGN_CONFIG_DIR (=~/.config/thegn-dev), THEGN_DIR, THEGN_CHANNEL,
          # THEGN_CONTROL_SOCKET, THEGN_SESSION_ID, THEGN_BIN, THEGN_WORKTREE and
          # THEGN_NO_MIGRATE. Inheriting them made config-path tests assert the
          # dev instance's layout instead of the default one, which failed the
          # alpha.139 push for anyone pushing from inside such a pane. A hook is
          # the user's own gate, never a pane's identity, so scrub them too.
          #
          # `just test` runs cargo-nextest — one source of truth with CI. The doctest pass
          # is `just test-doc`, deliberately CI-only: it is a third
          # full-workspace compile and the repo has no runnable doctests, so
          # paying for it on every push bought nothing.
          cargo-test = {
            enable = true;
            name = "cargo test";
            entry = "scripts/pre-push-test-gate.sh env -u GIT_DIR -u GIT_INDEX_FILE -u GIT_WORK_TREE -u GIT_COMMON_DIR -u GIT_NAMESPACE -u GIT_OBJECT_DIRECTORY -u GIT_ALTERNATE_OBJECT_DIRECTORIES -u THEGN_SANDBOX -u THEGN_CONFIG_DIR -u THEGN_DIR -u THEGN_CHANNEL -u THEGN_CONTROL_SOCKET -u THEGN_SESSION_ID -u THEGN_BIN -u THEGN_WORKTREE -u THEGN_NO_MIGRATE just test";
            language = "system";
            pass_filenames = false;
            stages = ["pre-push"];
          };
          smoke = {
            enable = true;
            name = "smoke (hermetic CLI verbs)";
            # Same `env -u` scrub as the cargo-test hook above, and for a sharper
            # reason here. Hooks run with GIT_DIR/GIT_INDEX_FILE set, and smoke
            # builds its own throwaway repos — inheriting those points its git at
            # the REAL one. From the canonical checkout that merely made the
            # fixtures non-hermetic; from a linked worktree it tries to
            # force-update a `main` that is checked out elsewhere, and git
            # refuses:
            #
            #   fatal: cannot force update the branch 'main' used by worktree at …
            #
            # which failed `git push` for every worktree, i.e. exactly the
            # workflow this repo is built around.
            #
            # The scrub must be the WHOLE set (`util::GIT_ENV_VARS`), not just
            # the two obvious names: git rejects `GIT_WORK_TREE` without a
            # `GIT_DIR`, so removing half the pair swaps one failure for another
            #
            #   fatal: GIT_WORK_TREE not allowed without specifying GIT_DIR
            #
            # — which is exactly what a partial fix produced here.
            entry = "env -u GIT_DIR -u GIT_INDEX_FILE -u GIT_WORK_TREE -u GIT_COMMON_DIR -u GIT_NAMESPACE -u GIT_OBJECT_DIRECTORY -u GIT_ALTERNATE_OBJECT_DIRECTORIES -u THEGN_SANDBOX -u THEGN_CONFIG_DIR -u THEGN_DIR -u THEGN_CHANNEL -u THEGN_CONTROL_SOCKET -u THEGN_SESSION_ID -u THEGN_BIN -u THEGN_WORKTREE -u THEGN_NO_MIGRATE just smoke";
            language = "system";
            pass_filenames = false;
            stages = ["pre-push"];
          };
        };
      };

      # The one hook-adjacent bit of shell that git-hooks.nix itself doesn't do.
      # Skipped on CI: every job runs `nix develop --command just <gate>` in a
      # throwaway checkout whose hooks are never fired, so this diagnostic is
      # pure noise there. The detector is in the Nix store: it never executes a
      # file from the checkout and never mutates a hook or configuration file.
      hookExtras = ''
        if [ -z "''${CI:-}" ]; then
          # Backstop for a missing config: let prek SKIP its hooks rather than
          # abort the commit. This is optional developer compatibility only; the
          # real gates remain pre-push (clippy/test/smoke) and CI/merge checks.
          # Mirrors the PREK_ALLOW_NO_CONFIG injected into thegn sandboxes
          # (crates/thegn-core/src/sandbox.rs).
          export PREK_ALLOW_NO_CONFIG=1

          # Do not install or invoke a checkout hook. Report an old exact legacy
          # installation only through immutable trusted code; cleanup is an
          # explicit user action after review and is never performed here.
          if ! ${pkgs.python3}/bin/python3 ${./nix/detect-legacy-post-checkout.py}; then
            echo "thegn: legacy checkout-hook detector could not complete; inspect the repository-local hooks directory manually" >&2
          fi
        fi
      '';

      # This checkout's debug build under its own name, with throwaway state.
      thegnDebug = pkgs.writeShellScriptBin "thegn-debug" (builtins.readFile ./scripts/thegn-debug.sh);

      # Shared dev-shell shellHook (mold linker, sccache on a per-mount-ns socket,
      # CARGO_BUILD_JOBS headroom, pinned yazi, OpenSpec seeding). Used by BOTH the
      # full `default` shell and the trimmed `sprite-full` shell so they never drift.
      devShellHook = ''
        export THEGN_PRE_COMMIT_CONFIG="${preCommit.config.configFile}"
        # An already-running pane may carry an old debug build on PATH. Drop
        # managed debug directories before exposing this environment.
        thegn_old_ifs=$IFS
        IFS=:
        thegn_clean_path=
        for thegn_path_entry in $PATH; do
          IFS=$thegn_old_ifs
          case "$thegn_path_entry" in
            "$PWD"/target|"$PWD"/target/*) continue ;;
          esac
          if [ -n "$thegn_clean_path" ]; then thegn_clean_path="$thegn_clean_path:$thegn_path_entry"; else thegn_clean_path=$thegn_path_entry; fi
          IFS=:
        done
        IFS=$thegn_old_ifs
        export PATH="$thegn_clean_path"
        thegn_path_command=$(command -v thegn || true)
        case "$thegn_path_command" in
          "$PWD"/target/*) echo "thegn dev shell: refusing debug binary on PATH: $thegn_path_command" >&2; return 1 ;;
        esac
        # Never put target/ on PATH: `thegn` means the installed stable binary,
        # `thegn-dev` the dev instance, and `thegn-debug` (a package of this
        # shell) this checkout's debug build with throwaway state.
        # Point pkg-config at the nix OpenSSL .pc files. Without this,
        # PKG_CONFIG_PATH is empty and pkg-config falls back to its host
        # default search path (/usr/lib/.../pkgconfig). This keeps any system
        # native build dependencies hermetic on hosts whose pkg-config points
        # into a partial host dev tree.
        # (nix ships OpenSSL's .pc under lib/pkgconfig.)
        export PKG_CONFIG_PATH="${pkgs.openssl.dev}/lib/pkgconfig''${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
        # Link with mold on the linux-gnu host triple — cuts incremental link
        # time for every cargo invocation (build/clippy/test/coverage), so the
        # pre-push gate and all `nix develop --command just …` CI jobs are
        # cheaper. Scoped to this triple so `check-cross` (macOS/Windows/wasm)
        # is unaffected; the packaged `nix build` never enters this shell.
        export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold"
        # Compilation cache, split by crate kind. sccache (RUSTC_WRAPPER) caches
        # registry/git dependencies, which Cargo never builds incrementally, so
        # cold worktrees and branch switches reuse them. Workspace crates build
        # with Cargo's dev-profile incremental (the default; do NOT export
        # CARGO_INCREMENTAL=0). sccache declines to cache incremental units, and
        # a crate a lane edits would miss the cache anyway, so this costs nothing
        # and makes the second clippy/check after an edit fast. Cost: extra
        # target/debug/incremental disk per worktree; throwaway gate targets
        # lose nothing.
        # Host/dev-shell input only. `[sandbox].compiler_cache` is the sole
        # authority at the containment boundary and strips this by default.
        export RUSTC_WRAPPER=sccache
        # Bound the sccache cache so it can't creep unbounded on the dev box
        # (the compile cache is disk; a full fs makes target/ writes fail with
        # ENOSPC/EROFS mid-build). Honor an already-set value.
        export SCCACHE_CACHE_SIZE="''${SCCACHE_CACHE_SIZE:-20G}"
        # Pin the sccache server to a per-mount-namespace socket. thegn
        # development happens inside sandboxes (bwrap; the AI agent's own
        # bwrap) that bind-mount this worktree writable into a fresh mount
        # namespace. sccache's default server is a long-lived daemon reached
        # over the shared loopback endpoint — so a sandbox reuses a server
        # left over from a *different* (often now-defunct) namespace whose
        # view of this worktree's target/ is stale/read-only, and every
        # compile dies with "Read-only file system (os error 30)". Keying the
        # server socket to our mount-namespace inode gives each namespace its
        # own server (lazily spawned here, where target/ is writable) and
        # never contacts a foreign one. Guarded: only when sccache is present,
        # neither endpoint var is already set (CI wires its own), and /proc is
        # available (skips non-Linux). The short /tmp path stays under the
        # AF_UNIX SUN_LEN (~108) limit.
        if command -v sccache >/dev/null 2>&1 \
          && [ -z "''${SCCACHE_SERVER_UDS:-}" ] && [ -z "''${SCCACHE_SERVER_PORT:-}" ]; then
          _mnt_ns=$(readlink /proc/self/ns/mnt 2>/dev/null | tr -dc '0-9')
          if [ -n "$_mnt_ns" ]; then
            export SCCACHE_SERVER_UDS="/tmp/sccache-$(id -u)-$_mnt_ns.sock"
          fi
          unset _mnt_ns
        fi
        # Leave headroom so heavy builds don't peg the machine (parallel
        # rustc/codegen jobs); computed here since Nix eval can't see nproc.
        #
        # Capped at 8 rather than `nproc - 2`. This is a WORKTREE-oriented tool
        # and several worktrees build at once, so the old rule handed EACH of
        # them all-but-two cores: three concurrent `just test` runs meant ~66
        # rustc on a 24-core box, which is how the machine ended up pinned at
        # 100% with the desktop starved. At 8, two concurrent worktrees sum to
        # the `[sandbox.limits] cpu_total` ceiling instead of each claiming it.
        # Still overridable for a deliberate one-off: `CARGO_BUILD_JOBS=20 just build`.
        if [ -z "''${CARGO_BUILD_JOBS:-}" ]; then
          _jobs=$(nproc 2>/dev/null || echo 4)
          [ "$_jobs" -gt 8 ] && _jobs=8
          [ "$_jobs" -lt 1 ] && _jobs=1
          export CARGO_BUILD_JOBS="$_jobs"
        fi
        # Point dev thegn at the pinned yazi (the package wires this too).
        export THEGN_YAZI_BIN="${yaziPinned}/bin/yazi"
        # Spec-driven development (OpenSpec): telemetry off, no host writes.
        export OPENSPEC_TELEMETRY=0 DO_NOT_TRACK=1
        # Seed the Claude Code /opsx commands (gitignored, regenerable) if a
        # fresh worktree lacks them. Cheap; idempotent.
        if [ ! -d .claude/commands/opsx ] && [ -f openspec/config.yaml ]; then
          openspec init --tools claude --profile core --force >/dev/null 2>&1 || true
        fi
        # Keep the push connection alive across the long pre-push gate. `git
        # push` over SSH opens the connection to the remote, then runs the
        # pre-push hook (clippy + `just test` + smoke — minutes of workspace
        # compile) with that connection sitting IDLE, and only transfers once
        # the gate is green. A server/NAT idle timeout kills the idle
        # connection during the gate, so the push dies with a broken pipe
        # AFTER the gate passed (and a piped `| tail` hides the failure) — the
        # symptom recorded in push-main-prepush-ssh-timeout. Client keepalives
        # hold it open: 30s × 240 ≈ 2h, comfortably past the heaviest cold
        # gate. The gate stays whole (with remote CI off it is the only thing
        # protecting main); we stop it dropping the push, not gut it. Append to
        # a user-set GIT_SSH_COMMAND rather than clobber it, and only once.
        if ! printf '%s' "''${GIT_SSH_COMMAND:-}" | grep -q ServerAliveInterval; then
          export GIT_SSH_COMMAND="''${GIT_SSH_COMMAND:-ssh} -o ServerAliveInterval=30 -o ServerAliveCountMax=240"
        fi
        # Quiet podman→docker compatibility (DOCKER_HOST + guarded ~/.docker
        # self-heal). Read-only tolerant so the sandbox's read-only /home bind
        # never turns it into "ln: … Read-only file system" noise. Kept in its own
        # file so the `sprite-full` shell (which reuses this hook) shares one impl.
        source ${./nix/dev-docker-shim.sh}
        echo "thegn dev shell — 'cargo build', 'just host', 'just smoke', 'nix fmt', 'just openspec'"
      '';
    in {
      packages =
        {
          default = defaultPkg;
          thegn = defaultPkg;
          # Stable thegn in pinned Alacritty with a launcher-scoped Nerd Font.
          batteries = batteries;
          # The host binary WITHOUT the adjacent x86_64-linux musl bridge.
          #
          # `default` builds the workspace twice on x86_64-linux — once natively
          # and once cross-compiled to musl for `thegn-musl` — so it costs
          # roughly double what the shipped stable binary costs. The bridge only
          # serves provider microVMs, which are dev-channel-only, so the routine
          # CI gate builds this instead (`just nix-build`) and the full install
          # is verified on demand (`just nix-build-full`, and before a release).
          thegn-nobridge = thegn;
          # The dev release channel (`nix build .#dev` / `nix run .#dev`): the
          # same host with experimental subsystems enabled, as `thegn-dev`;
          # on x86_64-linux its wrapper points THEGN_BRIDGE_BINARY at the musl bridge.
          dev = thegnDev;
          thegn-dev = thegnDev;
          # The pinned yazi thegn drives for the file-manager drawer.
          yazi = yaziPinned;
          # The muse e2e harness (`nix run .#muse`, also on the dev-shell PATH).
          muse = musePkg;
          # The OpenSpec CLI for spec-driven development (`nix run .#openspec`).
          openspec = openspec;
          # Lint and format tools for agent workers. A NixOS login shell (`bash -lc`, as codex runs
          # every command) resets PATH but keeps `${XDG_STATE_HOME}/nix/profile/bin`; `just
          # pipeline-tools <state dir>` puts this env there.
          lint-tools = pkgs.buildEnv {
            name = "thegn-lint-tools";
            paths = [treefmtWrapper pkgs.shellcheck pkgs.yamllint pkgs.just] ++ fmtPackages;
          };
        }
        # Linux-only artifacts. Not merely unbuildable on darwin — the two images
        # fail to EVALUATE there (`shadow`/`procps` refuse a darwin hostPlatform),
        # which would take `nix flake show` / `nix flake check` down with them on a
        # Mac. The musl bridge is an x86_64-linux artifact cross-built from a Linux
        # host; see `defaultPkg` above.
        // pkgs.lib.optionalAttrs pkgs.stdenv.isLinux {
          # Static musl bridge binary (`nix build .#thegn-musl`) — pushed into
          # provider microVMs as the resident agent (8-B.3).
          thegn-musl = thegnMusl;
          # The native GPU client (`nix build .#thegn-gui`, `nix run .#thegn-gui
          # -- --demo`). Linux only: nix/thegn-gui.nix wires the dlopened
          # Wayland/X11/Vulkan libraries and the NixOS driver path.
          thegn-gui = thegnGui;
          # The browser client bundle (`nix build .#thegn-web`), also baked
          # into the server image as its default `serve.browser_bundle_dir`.
          thegn-web = thegnWeb;
          # The multi-arch base sandbox image (per-arch; `just image-build` loads
          # it locally, CI pushes both arches + a manifest list).
          sandbox-image = import ./nix/sandbox-image.nix {pkgs = imagePkgs;};
          # Fly.io boot image: sshd entrypoint + baked toolchain, so a Fly machine
          # boots straight into a reachable shell (`template = "image:<ref>"`).
          fly-sandbox-image = import ./nix/fly-sandbox-image.nix {inherit pkgs rustToolchain;};
        }
        // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          thegn-server-image = thegnServerImage;
        }
        // pkgs.lib.optionalAttrs (system == "aarch64-darwin") {
          # The derivation is a Linux OCI archive, built by a configured remote
          # x86_64-linux builder and loaded by native Podman on macOS.
          thegn-server-image = self.packages.x86_64-linux.thegn-server-image;
        }
        # Wine for `just test-windows-wine` (test/wine-runner.sh), which RUNS the
        # x86_64-pc-windows-gnu test binaries rather than only typechecking them.
        #
        # A package the recipe builds on demand, NOT a dev-shell member: the
        # closure is ~790 MB (wineWow64Packages.minimal; the default `wine64` is
        # ~1.9 GB, mostly samba/gstreamer/sane a console test never loads), and
        # putting it in devShells.default would make every `nix develop` and
        # every CI job pay that download for a gate almost nobody runs. CLAUDE.md
        # forbids a second dev shell, and this is not one: it is one pinned
        # tool, locked by flake.lock like everything else.
        #
        # `minimal` drops the optional media/network/printing deps; WoW64 is the
        # upstream 64-bit mode since wine 9 (one `wine` loader, no wine32 tree).
        # x86_64-linux only: Wine executes x86_64 PE natively, not on aarch64.
        // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          wine = pkgs.wineWow64Packages.minimal;
        };

      # The bare, one-command try: `nix run github:blakeashleyjr/thegn` with no
      # `#attr` resolves `apps.default` (falling back to `packages.default` +
      # `meta.mainProgram`). Declaring the app makes that entrypoint an output of
      # the flake instead of an inference from the package, and it names the
      # stable binary explicitly — README and docs/help document this command as
      # the zero-install try, and `test/nix_metadata_test.py` pins the path so a
      # rename cannot silently document a program that does not exist.
      apps =
        {
          default = {
            type = "app";
            # The stable host: same wrapper `nix profile install` would put on PATH.
            program = "${defaultPkg}/bin/thegn";
          };
        }
        # The native GPU client (the `gui/` workspace), Linux only.
        // pkgs.lib.optionalAttrs pkgs.stdenv.isLinux {
          thegn-gui = {
            type = "app";
            program = "${thegnGui}/bin/thegn-gui";
          };
        };

      # `nix fmt` formats every tracked file via treefmt.toml.
      formatter = treefmtWrapper;

      # Stable from a published release archive, no local compile:
      #   programs.thegn.package = inputs.thegn.legacyPackages.${system}.releasePackage inputs.thegn-release;
      # where `thegn-release` is a `flake = false` input on the gnu archive of the same tag.
      legacyPackages = pkgs.lib.optionalAttrs (system == "x86_64-linux") {
        releasePackage = archive:
          pkgs.callPackage ./nix/release-package.nix {
            inherit archive yaziDeps;
            yazi = yaziPinned;
            src = thegnSrc;
            version = cargoVersion;
          };
      };

      checks = {
        # `nix flake check` gates on a clean build, formatting, and clippy.
        build = thegn;
        version-metadata = assert cargoLicense == "MIT OR Apache-2.0";
        assert thegn.version == cargoVersion;
        assert thegnDev.version == cargoVersion;
        assert (system != "x86_64-linux" || thegnMusl.version == cargoVersion);
        assert cargoArtifacts.version == cargoVersion;
        assert thegn.meta.license == (with pkgs.lib.licenses; [mit asl20]);
        assert thegnDev.meta.license == (with pkgs.lib.licenses; [mit asl20]);
        assert (system != "x86_64-linux" || thegnMusl.meta.license == (with pkgs.lib.licenses; [mit asl20]));
        assert (pkgs.callPackage ./nix/package.nix {
          src = thegnSrc;
          yazi = yaziPinned;
          inherit yaziDeps craneLib cargoArtifacts;
          version = "9.9.9";
        }).version
        == "9.9.9";
        assert (pkgs.callPackage ./nix/package.nix {
          src = thegnSrc;
          yazi = yaziPinned;
          inherit yaziDeps craneLib cargoArtifacts;
          version = "9.9.9";
        }).pname
        == "thegn";
        assert (pkgs.callPackage ./nix/package.nix {
          src = thegnSrc;
          yazi = yaziPinned;
          inherit yaziDeps craneLib cargoArtifacts;
          version = "9.9.9-rc.1";
          channel = "dev";
        }).version
        == "9.9.9-rc.1";
        assert (pkgs.callPackage ./nix/package.nix {
          src = thegnSrc;
          yazi = yaziPinned;
          inherit yaziDeps craneLib cargoArtifacts;
          version = "9.9.9-rc.1";
          channel = "dev";
        }).pname
        == "thegn-dev";
          pkgs.runCommand "thegn-version-metadata" {nativeBuildInputs = [pkgs.gnugrep];} ''
            set -euo pipefail
            test "$(${thegn}/bin/thegn --version)" = "thegn ${cargoVersion}"
            test "$(${thegnDev}/bin/thegn-dev --version)" = "thegn ${cargoVersion}"
            test -f ${thegn}/share/licenses/thegn/LICENSE-MIT
            test -f ${thegn}/share/licenses/thegn/LICENSE-APACHE
            test -f ${thegnDev}/share/licenses/thegn-dev/LICENSE-MIT
            test -f ${thegnDev}/share/licenses/thegn-dev/LICENSE-APACHE
            ${pkgs.lib.optionalString (system == "x86_64-linux") ''
              test "$(${thegnMusl}/bin/thegn --version)" = "thegn ${cargoVersion}"
              test -f ${thegnMusl}/share/licenses/thegn-musl/LICENSE-MIT
              test -f ${thegnMusl}/share/licenses/thegn-musl/LICENSE-APACHE
              ${pkgs.file}/bin/file -b ${thegnMusl}/bin/thegn | grep -q 'static'
              grep -q 'THEGN_BRIDGE_BINARY' ${thegnDev}/bin/thegn-dev
              grep -q '${thegnMusl}/bin/thegn' ${thegnDev}/bin/thegn-dev
            ''}
            for package_names in "${thegn}:thegn:tg" "${thegnDev}:thegn-dev:tg-dev"; do
              IFS=: read -r package primary_name alias_name <<< "$package_names"
              for name in "$primary_name" "$alias_name"; do
                # installShellCompletion names bash completions <cmd>.bash (bash-completion loads that name).
                bash_completion="$package/share/bash-completion/completions/$name.bash"
                zsh_completion="$package/share/zsh/site-functions/_$name"
                fish_completion="$package/share/fish/vendor_completions.d/$name.fish"
                test -s "$bash_completion"
                grep -q -- "$name" "$bash_completion"
                test -s "$zsh_completion"
                grep -q -- "$name" "$zsh_completion"
                grep -q "^#compdef $name" "$zsh_completion"
                test -s "$fish_completion"
                grep -q -- "$name" "$fish_completion"
              done
            done
            for name in thegn tg; do
              test ! -e "${thegnDev}/share/bash-completion/completions/$name.bash"
              test ! -e "${thegnDev}/share/zsh/site-functions/_$name"
              test ! -e "${thegnDev}/share/fish/vendor_completions.d/$name.fish"
            done
            for name in thegn-dev tg-dev; do
              test ! -e "${thegn}/share/bash-completion/completions/$name.bash"
              test ! -e "${thegn}/share/zsh/site-functions/_$name"
              test ! -e "${thegn}/share/fish/vendor_completions.d/$name.fish"
            done
            touch $out
          '';
        dev-docker-shim =
          pkgs.runCommand "dev-docker-shim-test" {
            nativeBuildInputs = [pkgs.bash pkgs.coreutils pkgs.gnugrep pkgs.python3];
          } ''
            bash ${./nix/dev-docker-shim-test.sh} ${./nix/dev-docker-shim.sh}
            touch $out
          '';
        formatting =
          pkgs.runCommand "treefmt-check" {
            buildInputs = fmtPackages ++ [pkgs.treefmt pkgs.git];
          } ''
            set -euo pipefail
            cp -r ${self} src
            chmod -R u+w src
            cd src
            treefmt --config-file=${self}/treefmt.toml \
              --no-cache --fail-on-change --tree-root .
            touch $out
          '';
        clippy = thegn.overrideAttrs (old: {
          pname = "thegn-clippy";
          # --all-targets compiles test code, which embeds the test-only roots.
          src = testSrc;
          nativeBuildInputs = (old.nativeBuildInputs or []) ++ [pkgs.clippy];
          buildPhase = "cargo clippy --all-targets --offline -- -D warnings";
          installPhase = "touch $out";
          doCheck = false;
          dontFixup = true;
        });
        hm-module-eval = import ./nix/hm-module-eval.nix {
          inherit pkgs self thegn;
          lib = pkgs.lib;
        };
      };

      # Lean shell for sandboxes/sprites: ONLY what's needed to build + run
      # thegn (`cargo build`, `just build`/`just host`). Deliberately omits the
      # full dev closure — yazi + preview deps, openspec, muse, python,
      # hyperfine, the lint/format stack — which a build sandbox doesn't need and
      # which dominate the devShell's size (the slow part to seed/fetch on a fresh
      # sprite). Anything missing is one `nix shell nixpkgs#<tool>` away in-pane
      # (see the shellHook). Selected per-sandbox via `[sandbox] devshell =
      # "sandbox"` → `THEGN_DEVSHELL` → the repo `.envrc`'s `use flake` ref.
      devShells.sandbox = pkgs.mkShell {
        # zsh so a sandbox/sprite pane (which enters THIS devShell via
        # THEGN_DEVSHELL=sandbox) has a real login shell — the pane's shell probe
        # finds it instead of dropping to a bare `/bin/sh`.
        packages = [rustToolchain pkgs.just pkgs.zsh pkgs.gdu thegnDebug];
        shellHook =
          devShellHook
          + ''
            echo "thegn sandbox shell (lean: rust + just). Need a tool? Ephemeral:"
            echo "  nix shell nixpkgs#<tool>   |   persistent: nix profile install nixpkgs#<tool>"
          '';
      };

      # Lean shell for the macOS build/test and release flood gates.
      # The full devShell pulls openspec, whose `pnpm install` was OOM-killed on
      # the 7 GB macOS runner — that failure is the whole reason the macOS job
      # was disabled, and it was building a tool the job never invokes. This
      # includes the tools used by the build, test, and release flood recipes.
      devShells.ci = pkgs.mkShell {
        LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
        packages =
          [
            rustToolchain
            pkgs.just
            # `just test` runs `cargo nextest run --workspace`.
            pkgs.cargo-nextest
            # `just test-packaging` runs the pure release-policy Python suite.
            (pkgs.python3.withPackages (ps: [ps.pyyaml]))
            # The iroh-relay `check.sh` selftest in that suite drives curl.
            pkgs.curl
            # The perf harness uses associative arrays and a portable timeout.
            pkgs.bashInteractive
            pkgs.coreutils
            # Native SQLite/ring build scripts and optional Linux ALSA probing.
            pkgs.pkg-config
          ]
          ++ voiceNativeInputs;
      };

      # Dedicated Android/mobile build shell. androidenv supplies the pinned
      # SDK/NDK and accepts Google's licence here; aarch64-linux is excluded
      # because Google does not provide an NDK host build for that platform.
      devShells.mobile = pkgs.mkShell (
        {
          name = "thegn-mobile";
          packages =
            [mobileRustToolchain pkgs.cargo-ndk pkgs.jdk21_headless pkgs.just pkgs.gradle_8]
            ++ pkgs.lib.optionals androidSupported [androidSdk];
        }
        // pkgs.lib.optionalAttrs androidSupported {
          ANDROID_HOME = androidSdkRoot;
          ANDROID_SDK_ROOT = androidSdkRoot;
          ANDROID_NDK_ROOT = "${androidSdkRoot}/ndk/${androidNdkVersion}";
          ANDROID_NDK_HOME = "${androidSdkRoot}/ndk/${androidNdkVersion}";
        }
        // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          # Maven's aapt2 is dynamically linked and cannot run on NixOS.
          GRADLE_OPTS = "-Dorg.gradle.project.android.aapt2FromMavenOverride=${androidAapt2}";
        }
      );

      devShells.default = pkgs.mkShell {
        LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
        packages = with pkgs;
          [
            # rust toolchain (clippy/rustfmt/rust-analyzer + darwin/windows/wasm32 check targets)
            rustToolchain
            # `cargo-1.96`: the pinned MSRV toolchain behind `just check-msrv`
            msrvCargo
            # task runner + formatter (treefmt wrapper with all formatters on PATH)
            just
            treefmtWrapper
            # line-coverage for `just coverage`
            cargo-llvm-cov
            # faster test runner (`just test`)
            cargo-nextest
            # compilation cache (RUSTC_WRAPPER in shellHook below): shares crate
            # artifacts across thegn's many cold-target/ worktrees + branch
            # switches. Dev-shell only — the packaged `nix build` never enters here.
            sccache
            # linters
            shellcheck
            yamllint
            taplo
            # dependency gates (`just deps-audit`): advisories/licenses/dupes
            # (cargo-deny) + unused dependencies (cargo-machete)
            cargo-deny
            cargo-machete
            # startup benchmarks (`just bench`)
            hyperfine
            # run the GitHub Actions CI workflow locally in Docker/podman
            # (`just act`). Heavy (each job installs nix in-container); the fast
            # path for local checks is `just ci` / `just lint|test|smoke`.
            act
            # smoke.sh validates `--json` output with python's json module
            python3
            # `just smoke` inspects merge-queue rows directly with sqlite3.
            sqlite
            # a login shell for sandbox panes: thegn injects this devShell's PATH
            # into bwrap/OCI panes (which ship no zsh of their own), so the pane's
            # shell probe finds zsh instead of dropping to a bare `/bin/sh`.
            zsh
            # runtime tools thegn shells out to
            git
            fzf
            gum
            lazygit
            delta
            gh
            gdu
            # the e2e harness (`just e2e`) and the interactive TUI driver (`muse session`)
            musePkg
            # spec-driven development CLI (`openspec`, `just openspec*`)
            openspec
          ]
          # The same pinned yazi as the package, so the drawer's preview tools
          # resolve on PATH and `just host` runs the version thegn ships.
          ++ voiceNativeInputs
          ++ [yaziPinned thegnDebug]
          ++ yaziDeps
          # Faster linker, wired via CARGO_TARGET_*_RUSTFLAGS in shellHook
          # below. Linux-only in nixpkgs — gate it so the shell evaluates on
          # macOS (where the default ld64 is used instead).
          ++ pkgs.lib.optionals pkgs.stdenv.isLinux [pkgs.mold]
          # Sandbox helper thegn shells out to at runtime (`just live` runs
          # the dev instance's binary with this shell's PATH): `bwrap`.
          ++ pkgs.lib.optionals pkgs.stdenv.isLinux [pkgs.bubblewrap]
          # Exact idle child-process counting for the Linux soak harness.
          ++ pkgs.lib.optionals pkgs.stdenv.isLinux [pkgs.strace]
          # prek + the hook binaries (see `preCommit` above). The shell provides
          # hook setup tools; sandbox/sprite panes run inside a read-only /nix
          # with PREK_ALLOW_NO_CONFIG already injected.
          ++ preCommit.enabledPackages;
        # hookExtras runs AFTER preCommit.shellHook so its read-only legacy
        # diagnostic sees the final generated-hook configuration. The upstream
        # installer is disabled above; shell entry never writes `.git/hooks`.
        shellHook = devShellHook + mingwCrossEnv + preCommit.shellHook + hookExtras;
      };

      # Trimmed "full replica" shell for sprites / provider sandboxes: everything
      # `just ci` needs MINUS the weight that dominates the closure on a fresh
      # Firecracker microVM — rust-docs + darwin/windows cross-targets (via
      # `spriteRustToolchain`), the `muse` e2e harness (a from-source Rust compile),
      # `act`, `hyperfine`, and `python`. Keeps the full lint/format/coverage
      # stack, openspec, yazi + preview deps, and the git tooling thegn shells out
      # to. Selected via `[env.sprites.sandbox] devshell = "sprite-full"` →
      # THEGN_DEVSHELL → the repo `.envrc`'s `use flake` ref. `just check-cross` /
      # `just e2e` can't run here (no cross targets / no muse) — by design; a missing
      # tool is one `nix shell nixpkgs#<tool>` away in-pane. Reuses `devShellHook`
      # (sccache/mold/yazi/openspec) so it never drifts from `default`.
      devShells.sprite-full = pkgs.mkShell {
        LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
        packages = with pkgs;
          [
            spriteRustToolchain
            just
            treefmtWrapper
            cargo-llvm-cov
            cargo-nextest
            sccache
            shellcheck
            yamllint
            taplo
            cargo-deny
            cargo-machete
            zsh
            git
            fzf
            gum
            lazygit
            delta
            gh
            gdu
            openspec
          ]
          ++ voiceNativeInputs
          ++ [yaziPinned thegnDebug]
          ++ yaziDeps
          ++ pkgs.lib.optionals pkgs.stdenv.isLinux [pkgs.mold];
        shellHook = devShellHook;
      };
    })
    // {
      # home-manager module — installs thegn AND renders ~/.config/thegn/config.toml
      # from typed options. Imported as:
      #   imports = [ inputs.thegn.homeManagerModules.default ];
      homeManagerModules.default = import ./nix/hm-module.nix self;
      # nix-darwin module — installs the binary system-wide. Deliberately thin:
      # nix-darwin has no per-user config-file mechanism, so configuration stays
      # home-manager's job (the two compose). Imported as:
      #   imports = [ inputs.thegn.darwinModules.default ];
      darwinModules.default = import ./nix/darwin-module.nix self;
    };
}
