# Host-neutral Linux OCI image for a long-lived `thegn serve` process.
#
# This image contains the release host binary, the static musl worker binary,
# and the tools the server may invoke. Host recipes choose the registry and
# runtime network configuration.
{
  pkgs,
  thegn,
  thegnMusl,
  # The browser client bundle (nix/thegn-web.nix), served at `/`.
  thegnWeb,
  version,
}: let
  uid = "1000";
  gid = "1000";
  runtimeDir = "/run/user/${uid}";

  # mosh-server refuses to start without a UTF-8 native locale. Build only the
  # locales the image needs: the full glibcLocales archive is far larger.
  locales = pkgs.glibcLocales.override {
    allLocales = false;
    locales = ["C.UTF-8/UTF-8" "en_US.UTF-8/UTF-8"];
  };

  bridgeAlias = pkgs.runCommand "thegn-server-bridge-alias" {} ''
    mkdir -p $out/bin
    ln -s ${thegnMusl}/bin/thegn $out/bin/thegn-musl
  '';

  # Defines thegn_secret_handoff: secrets travel to thegn in an inherited pipe,
  # never in the environment that /proc/<pid>/environ shows to uid ${uid}.
  secretHandoff = builtins.readFile ./server-secret-handoff.sh;

  adminWrapper = pkgs.writeShellScriptBin "thegn-admin" ''
    ${secretHandoff}
    # Run admin verbs as the server user against the serve daemon's state and socket.
    if [ "$EUID" = ${uid} ]; then
      thegn_secret_refuse_exposed || exit 1
      exec ${pkgs.coreutils}/bin/env HOME=/data XDG_STATE_HOME=/data \
        XDG_RUNTIME_DIR=${runtimeDir} ${thegn}/bin/thegn "$@"
    fi
    # Still root here, so uid ${uid} cannot read this shell's environment.
    PATH="${pkgs.coreutils}/bin:$PATH" thegn_secret_handoff || exit 1
    exec ${pkgs.su-exec}/bin/su-exec ${uid}:${gid} ${pkgs.coreutils}/bin/env \
      HOME=/data XDG_STATE_HOME=/data XDG_RUNTIME_DIR=${runtimeDir} \
      ${thegn}/bin/thegn "$@"
  '';

  # Run `command` with the caller's arguments as the server user, against the
  # serve daemon's state and socket. A root shell drops to the server user first,
  # so nothing it writes under /data is root-owned. An SSH shell may not inherit
  # the image environment, so the on_missing default is repeated here.
  adminScript = name: command:
    pkgs.writeShellScriptBin name ''
      set -- ${pkgs.coreutils}/bin/env HOME=/data XDG_STATE_HOME=/data \
        XDG_RUNTIME_DIR=${runtimeDir} \
        THEGN_SANDBOX_ON_MISSING="''${THEGN_SANDBOX_ON_MISSING:-fail}" \
        ${command} "$@"
      if [ "$(${pkgs.coreutils}/bin/id -u)" = ${uid} ]; then
        exec "$@"
      fi
      exec ${pkgs.su-exec}/bin/su-exec ${uid}:${gid} "$@"
    '';

  # For everything that is not a thegn verb: git, gh, and editing the config.
  # Arguments go to the shell, so `-c 'command'` runs one command.
  adminShell = adminScript "thegn-admin-shell" "/bin/sh";

  # Runs as the server user, so the file and its directories belong to uid
  # ${uid}. An existing config (even a dangling symlink) is never touched; the
  # temporary file keeps an interrupted first boot from leaving a partial one.
  seedConfig = pkgs.writeShellScript "thegn-server-seed-config" ''
    set -eu
    dir=/data/.config/thegn
    config="$dir/config.toml"
    if [ -e "$config" ] || [ -L "$config" ]; then exit 0; fi
    umask 077
    ${pkgs.coreutils}/bin/mkdir -p "$dir"
    printf '%s\n' "$THEGN_CONFIG_SEED" >"$config.seed"
    ${pkgs.coreutils}/bin/mv -n -- "$config.seed" "$config"
  '';

  runtimeEnv = pkgs.buildEnv {
    name = "thegn-server-env";
    paths = [
      thegn
      bridgeAlias
      adminWrapper
      adminShell
      pkgs.git
      pkgs.gh
      pkgs.openssh
      pkgs.cacert
      pkgs.tini
      pkgs.su-exec
      pkgs.coreutils
      pkgs.mosh
      pkgs.ncurses
      pkgs.procps
      (pkgs.lib.getBin pkgs.sqlite)
    ];
    pathsToLink = ["/bin" "/share"];
  };

  etcFiles = pkgs.runCommand "thegn-server-etc" {} ''
    mkdir -p $out/etc/thegn
    # Opt-in first-boot config for the Fly recipe; see the entrypoint.
    cp ${../packaging/fly-server/config.toml} $out/etc/thegn/fly-server.toml
    cat > $out/etc/passwd <<EOF
    root:x:0:0:root:/root:/bin/sh
    thegn:x:${uid}:${gid}:thegn:/data:/bin/sh
    nobody:x:65534:65534:nobody:/nonexistent:/bin/false
    EOF
    cat > $out/etc/group <<EOF
    root:x:0:
    thegn:x:${gid}:
    nogroup:x:65534:
    EOF
  '';

  entrypoint = pkgs.writeShellScript "thegn-server-entrypoint" ''
    set -eu
    ${secretHandoff}
    mkdir -p /data
    # A volume mounted over /data hides the image layer's chown. Hand the top
    # directory to the service user only when its uid differs. Never recurse:
    # existing state keeps its owners and modes.
    if [ "$(stat -c %u /data)" != "${uid}" ]; then
      if ! chown ${uid}:${gid} /data || ! chmod 0700 /data; then
        echo "thegn-server: cannot hand /data to ${uid}:${gid}; fix the volume's ownership" >&2
        exit 1
      fi
    fi
    # A host recipe may name a seed config for an empty volume. An existing
    # config is never overwritten. Written as the service user.
    seed="''${THEGN_SERVER_SEED_CONFIG:-}"
    config=/data/.config/thegn/config.toml
    if [ -n "$seed" ] && [ ! -e "$config" ] && [ ! -L "$config" ]; then
      ${pkgs.su-exec}/bin/su-exec ${uid}:${gid} \
        ${pkgs.coreutils}/bin/install -D -m 0600 "$seed" "$config"
    fi
    runtime_dir=${runtimeDir}
    mkdir -p "$runtime_dir"
    chown ${uid}:${gid} "$runtime_dir"
    chmod 0700 "$runtime_dir"
    for sock in "$runtime_dir"/thegn/*/daemon.sock; do
      [ -S "$sock" ] || continue
      rm -f -- "$sock"
    done
    export HOME=/data
    # A host may supply a first-boot server config as TOML text.
    if [ -n "''${THEGN_CONFIG_SEED:-}" ]; then
      if ! ${pkgs.su-exec}/bin/su-exec ${uid}:${gid} ${seedConfig}; then
        echo "thegn-server: cannot seed /data/.config/thegn/config.toml; fix its ownership" >&2
        exit 1
      fi
      unset THEGN_CONFIG_SEED
    fi
    export XDG_STATE_HOME=/data
    export XDG_RUNTIME_DIR="$runtime_dir"
    export THEGN_ADMIN_WRAPPER=/bin/thegn-admin
    export THEGN_BRIDGE_BINARY=/bin/thegn-musl
    # The bundle in this image is only a fallback: `thegn serve` uses it when
    # `serve.browser_bundle_dir` (config or THEGN_SERVE_BROWSER_BUNDLE_DIR) is
    # empty, so an operator's own bundle or `browser_bundle_dir = "off"` wins.
    export THEGN_SERVE_PACKAGED_BROWSER_BUNDLE_DIR="${thegnWeb}"
    # Last, so that no process running as uid ${uid} is exec'd with a secret.
    thegn_secret_handoff
    exec ${pkgs.tini}/bin/tini -- ${pkgs.su-exec}/bin/su-exec ${uid}:${gid} \
      ${thegn}/bin/thegn serve --no-pair-url "$@"
  '';
in
  pkgs.dockerTools.buildLayeredImage {
    name = "thegn-server";
    tag = version;
    contents = [
      runtimeEnv
      etcFiles
      pkgs.dockerTools.usrBinEnv
      pkgs.dockerTools.binSh
    ];
    fakeRootCommands = ''
      mkdir -p ./data ./tmp
      mkdir -p ./run/user
      chmod 1777 ./tmp
      chown ${uid}:${gid} ./data
    '';
    config = {
      Entrypoint = ["${entrypoint}"];
      User = "0:0";
      Env = [
        "HOME=/data"
        "USER=thegn"
        "THEGN_ADMIN_WRAPPER=/bin/thegn-admin"
        "PATH=/bin:/usr/bin"
        # Control plane only: the image has no sandbox backend, and uid ${uid}
        # owns the state database and credentials, so a local agent or shell is
        # refused instead of run on the host. As an environment default it also
        # covers volumes whose config.toml already exists.
        "THEGN_SANDBOX_ON_MISSING=fail"
        "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
        "LANG=C.UTF-8"
        "LOCALE_ARCHIVE=${locales}/lib/locale/locale-archive"
        # ncurses has no `xterm-ghostty` entry, so Ghostty's own comes first.
        "TERMINFO_DIRS=${pkgs.ghostty.terminfo}/share/terminfo:/share/terminfo"
      ];
      Labels = {
        "thegn.managed" = "true";
        "thegn.image.role" = "server";
        "org.opencontainers.image.version" = version;
        "org.opencontainers.image.description" = "thegn host-neutral server runtime";
      };
    };
  }
