# Host-neutral Linux OCI image for a long-lived `thegn serve` process.
#
# This image contains the release host binary, the static musl worker binary,
# and the tools the server may invoke. Host recipes choose the registry and
# runtime network configuration.
{
  pkgs,
  thegn,
  thegnMusl,
  version,
}: let
  uid = "1000";
  gid = "1000";

  runtimeEnv = pkgs.buildEnv {
    name = "thegn-server-env";
    paths = [
      thegn
      thegnMusl
      pkgs.git
      pkgs.gh
      pkgs.openssh
      pkgs.cacert
      pkgs.tini
      pkgs.su-exec
      pkgs.coreutils
    ];
    pathsToLink = ["/bin" "/share"];
  };

  etcFiles = pkgs.runCommand "thegn-server-etc" {} ''
    mkdir -p $out/etc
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
    mkdir -p /data /tmp/thegn-runtime
    chown ${uid}:${gid} /data /tmp/thegn-runtime
    chmod 0700 /tmp/thegn-runtime
    export HOME=/data
    export XDG_STATE_HOME=/data
    export XDG_RUNTIME_DIR=/tmp/thegn-runtime
    exec ${pkgs.tini}/bin/tini -- ${pkgs.su-exec}/bin/su-exec ${uid}:${gid} \
      ${thegn}/bin/thegn serve
  '';
in
  pkgs.dockerTools.streamLayeredImage {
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
      chmod 1777 ./tmp
      chown ${uid}:${gid} ./data
    '';
    config = {
      Entrypoint = ["${entrypoint}"];
      Env = [
        "HOME=/data"
        "USER=thegn"
        "PATH=/bin:/usr/bin"
        "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
      ];
      Labels = {
        "thegn.managed" = "true";
        "thegn.image.role" = "server";
        "org.opencontainers.image.version" = version;
        "org.opencontainers.image.description" = "thegn host-neutral server runtime";
      };
    };
  }
