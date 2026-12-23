#!/usr/bin/env python3
"""Render the Mac host recipe: the launchd plist and the server's starter config.

    render.py plist --binary /opt/homebrew/bin/thegn --home /Users/build-host-1 [--bind 127.0.0.1:5380]
    render.py config --keychain-account build-host-1 [--bind 127.0.0.1:5380]

The health and control backend binds only to loopback, or to a tailnet address
(100.64.0.0/10 or fd7a:115c:a1e0::/48) with --allow-tailnet-plaintext. Any other
bind is refused, so the recipe never exposes the plaintext backend to a LAN.
"""

from __future__ import annotations

import argparse
import ipaddress
import plistlib
import re
import sys
from pathlib import Path
from xml.sax.saxutils import escape

HERE = Path(__file__).resolve().parent
TEMPLATE = HERE / "thegn-serve.plist.tmpl"
LABEL = "com.github.blakeashleyjr.thegn-serve"
DEFAULT_BIND = "127.0.0.1:5380"
DEFAULT_PATH = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
KEYCHAIN_SERVICE = "thegn-seal"
TAILNET_NETWORKS = (
    ipaddress.ip_network("100.64.0.0/10"),
    ipaddress.ip_network("fd7a:115c:a1e0::/48"),
)


class RecipeError(ValueError):
    pass


def split_bind(bind: str) -> tuple[str, int]:
    host, sep, port = bind.rpartition(":")
    if not sep or not host or not port.isdigit():
        raise RecipeError(f"bind must be HOST:PORT, got {bind!r}")
    if host.startswith("[") and host.endswith("]"):
        host = host[1:-1]
    number = int(port)
    if not 0 < number < 65536:
        raise RecipeError(f"bind port must be 1-65535, got {port}")
    return host, number


def bind_scope(bind: str) -> str:
    """Classify a bind as `loopback` or `tailnet`; refuse anything else."""
    host, _ = split_bind(bind)
    if host == "localhost":
        return "loopback"
    try:
        address = ipaddress.ip_address(host)
    except ValueError as error:
        raise RecipeError(f"bind host must be an IP address or localhost, got {host!r}") from error
    if address.is_loopback:
        return "loopback"
    if any(address in network for network in TAILNET_NETWORKS):
        return "tailnet"
    raise RecipeError(
        f"bind {bind} is neither loopback nor a tailnet address; "
        "the Mac recipe keeps the health and control backend off the LAN"
    )


def serve_extra_args(bind: str, allow_tailnet_plaintext: bool) -> list[str]:
    scope = bind_scope(bind)
    if scope == "loopback":
        return []
    if not allow_tailnet_plaintext:
        raise RecipeError(
            f"bind {bind} is a tailnet address; pass --allow-tailnet-plaintext to rely on "
            "the tailnet's WireGuard encryption, or keep loopback and front it with `tailscale serve`"
        )
    return ["--unsafe-allow-plaintext-non-loopback"]


def require_absolute(name: str, value: str) -> str:
    if not value.startswith("/"):
        raise RecipeError(f"{name} must be an absolute path, got {value!r}")
    if "\n" in value or "\0" in value:
        raise RecipeError(f"{name} must be a single-line path")
    return value.rstrip("/") or "/"


def render_plist(
    template: str,
    *,
    binary: str,
    home: str,
    bind: str = DEFAULT_BIND,
    state_dir: str | None = None,
    config_dir: str | None = None,
    log_dir: str | None = None,
    path: str = DEFAULT_PATH,
    label: str = LABEL,
    allow_tailnet_plaintext: bool = False,
) -> str:
    home = require_absolute("home", home)
    values = {
        "LABEL": label,
        "THEGN_BIN": require_absolute("binary", binary),
        "BIND": bind,
        "HOME": home,
        "STATE_DIR": require_absolute("state dir", state_dir or f"{home}/.thegn-serve/state"),
        "CONFIG_DIR": require_absolute("config dir", config_dir or f"{home}/.thegn-serve/config"),
        "LOG_DIR": require_absolute("log dir", log_dir or f"{home}/Library/Logs/thegn-serve"),
        "PATH": path,
    }
    extra = serve_extra_args(bind, allow_tailnet_plaintext)
    rendered = template.replace(
        "@EXTRA_ARGS@",
        "".join(f"\n    <string>{escape(arg)}</string>" for arg in extra),
    )
    for key, value in values.items():
        rendered = rendered.replace(f"@{key}@", escape(value))
    unresolved = sorted(set(re.findall(r"@[A-Z_]+@", rendered)))
    if unresolved:
        raise RecipeError(f"unresolved template markers: {unresolved}")
    plistlib.loads(rendered.encode("utf-8"))
    return rendered


def render_config(*, keychain_account: str, bind: str = DEFAULT_BIND) -> str:
    bind_scope(bind)
    account = keychain_account.strip()
    if not account or any(ch in account for ch in "\"\\\n"):
        raise RecipeError("keychain account must be a non-empty single-line name without quotes")
    return (
        "# thegn serve on a Mac (packaging/macos-host). Health and control stay on loopback or the tailnet.\n"
        "[serve]\n"
        f'bind = "{bind}"\n'
        "\n"
        "[secrets]\n"
        f"# The seal key lives in the login Keychain: service {KEYCHAIN_SERVICE}, account {account}.\n"
        f'key_source = "keychain:{account}"\n'
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)
    plist = sub.add_parser("plist", help="render the LaunchAgent plist")
    plist.add_argument("--binary", required=True)
    plist.add_argument("--home", required=True)
    plist.add_argument("--bind", default=DEFAULT_BIND)
    plist.add_argument("--state-dir")
    plist.add_argument("--config-dir")
    plist.add_argument("--log-dir")
    plist.add_argument("--path", default=DEFAULT_PATH)
    plist.add_argument("--label", default=LABEL)
    plist.add_argument("--allow-tailnet-plaintext", action="store_true")
    config = sub.add_parser("config", help="render the starter config.toml")
    config.add_argument("--keychain-account", required=True)
    config.add_argument("--bind", default=DEFAULT_BIND)
    args = parser.parse_args(argv)
    try:
        if args.command == "plist":
            output = render_plist(
                TEMPLATE.read_text(encoding="utf-8"),
                binary=args.binary,
                home=args.home,
                bind=args.bind,
                state_dir=args.state_dir,
                config_dir=args.config_dir,
                log_dir=args.log_dir,
                path=args.path,
                label=args.label,
                allow_tailnet_plaintext=args.allow_tailnet_plaintext,
            )
        else:
            output = render_config(keychain_account=args.keychain_account, bind=args.bind)
    except RecipeError as error:
        print(f"render.py: {error}", file=sys.stderr)
        return 2
    sys.stdout.write(output)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
