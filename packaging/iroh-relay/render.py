#!/usr/bin/env python3
"""Render the self-hosted iroh-relay config from config.toml.tmpl.

Usage: render.py --hostname relay.example.com --contact ops@example.com
                 [--template PATH] [--output PATH]

Writes to stdout unless --output is given. Exits 2 on invalid input.
"""

from __future__ import annotations

import argparse
import ipaddress
import re
import sys
import tomllib
from pathlib import Path


TEMPLATE = Path(__file__).resolve().with_name("config.toml.tmpl")
PLACEHOLDER = re.compile(r"@@([A-Z_]+)@@")
# RFC 1123 label: letters, digits and inner hyphens, 1..63 characters.
LABEL = re.compile(r"^(?!-)[A-Za-z0-9-]{1,63}(?<!-)$")
CONTACT = re.compile(r"^[^@\s\"'\\]+@[^@\s\"'\\]+$")


def validate_hostname(hostname: str) -> str:
    """Return hostname if it is a dotted DNS name (not an IP), else raise ValueError."""
    if not hostname or len(hostname) > 253:
        raise ValueError(f"invalid hostname {hostname!r}: must be 1..253 characters")
    try:
        ipaddress.ip_address(hostname)
    except ValueError:
        pass
    else:
        raise ValueError(f"invalid hostname {hostname!r}: an IP address cannot get a LetsEncrypt certificate")
    labels = hostname.split(".")
    if len(labels) < 2 or not all(LABEL.match(label) for label in labels):
        raise ValueError(
            f"invalid hostname {hostname!r}: expected a DNS name such as relay.example.com "
            "(no scheme, port, path or whitespace)"
        )
    if labels[-1].isdigit():
        raise ValueError(f"invalid hostname {hostname!r}: top-level label cannot be numeric")
    return hostname


def validate_contact(contact: str) -> str:
    """Return contact if it looks like a single email address, else raise ValueError."""
    if not CONTACT.match(contact):
        raise ValueError(f"invalid contact {contact!r}: expected one email address such as ops@example.com")
    return contact


def render(template: str, hostname: str, contact: str) -> str:
    """Fill the template's placeholders and check the result is complete, valid TOML."""
    values = {"HOSTNAME": validate_hostname(hostname), "CONTACT": validate_contact(contact)}
    rendered = template
    for key, value in values.items():
        rendered = rendered.replace(f"@@{key}@@", value)
    leftover = PLACEHOLDER.search(rendered)
    if leftover:
        raise ValueError(f"template placeholder {leftover.group(0)} has no value")
    try:
        tomllib.loads(rendered)
    except tomllib.TOMLDecodeError as error:
        raise ValueError(f"rendered config is not valid TOML: {error}") from error
    return rendered


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Render the iroh-relay config template.")
    parser.add_argument("--hostname", required=True, help="public DNS name of the relay")
    parser.add_argument("--contact", required=True, help="LetsEncrypt contact email")
    parser.add_argument("--template", type=Path, default=TEMPLATE)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args(argv)
    try:
        rendered = render(args.template.read_text(encoding="utf-8"), args.hostname, args.contact)
    except (OSError, ValueError) as error:
        print(f"render.py: {error}", file=sys.stderr)
        return 2
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(rendered, encoding="utf-8")
    else:
        sys.stdout.write(rendered)
    return 0


if __name__ == "__main__":
    sys.exit(main())
