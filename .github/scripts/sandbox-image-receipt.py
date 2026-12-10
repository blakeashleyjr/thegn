#!/usr/bin/env python3
"""Offline validation for sandbox-image publication receipts and manifests."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
import tempfile
from pathlib import Path


OID = re.compile(r"^[0-9a-f]{40}$")
DIGEST = re.compile(r"^sha256:[0-9a-f]{64}$")
TAG = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$", re.ASCII)
WORKFLOW = ".github/workflows/sandbox-image.yml"


def validate_tag(value: str) -> str:
    """Apply the workflow's byte-bounded canonical tag grammar."""
    if not isinstance(value, str):
        raise ValueError("tag must be a string")
    try:
        encoded = value.encode("ascii")
    except UnicodeEncodeError as exc:
        raise ValueError("tag must contain ASCII characters only") from exc
    if len(encoded) > 64 or not TAG.fullmatch(value):
        raise ValueError("tag is not a canonical OCI tag (1-64 ASCII bytes)")
    return value


def load_json(path: Path) -> dict:
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, json.JSONDecodeError) as exc:
        raise ValueError(f"cannot read JSON from {path}: {exc}") from exc
    if not isinstance(value, dict):
        raise ValueError(f"{path} must contain a JSON object")
    return value


def validate_receipt(receipt: dict) -> None:
    if receipt.get("schema") != 1:
        raise ValueError("unsupported receipt schema")
    if not isinstance(receipt.get("repository"), str) or not re.fullmatch(
        r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", receipt["repository"]
    ):
        raise ValueError("receipt repository is missing or invalid")
    if receipt.get("workflow") != WORKFLOW:
        raise ValueError("receipt workflow does not match the publisher")
    validate_tag(receipt.get("tag", ""))
    source = receipt.get("source")
    if not isinstance(source, dict) or not OID.fullmatch(
        str(source.get("commit", ""))
    ) or not OID.fullmatch(str(source.get("tree", ""))):
        raise ValueError("receipt source commit/tree must be full Git object IDs")
    if not OID.fullmatch(str(receipt.get("workflow_sha", ""))):
        raise ValueError("receipt workflow_sha must be a full Git object ID")
    generation = receipt.get("generation")
    if not isinstance(generation, dict) or any(
        not re.fullmatch(r"[0-9]{1,20}", str(generation.get(field, "")))
        for field in ("run_id", "run_attempt")
    ):
        raise ValueError("receipt generation needs numeric run_id and run_attempt")
    subjects = receipt.get("subjects")
    if not isinstance(subjects, dict) or any(
        not DIGEST.fullmatch(str(subjects.get(field, "")))
        for field in ("amd64", "arm64", "manifest")
    ):
        raise ValueError("receipt subjects need immutable sha256 digests")
    if subjects["amd64"] == subjects["arm64"]:
        raise ValueError("architecture subjects must be distinct")


def validate_manifest(receipt: dict, path: Path) -> None:
    raw = path.read_bytes()
    expected_digest = receipt["subjects"]["manifest"]
    actual_digest = "sha256:" + hashlib.sha256(raw).hexdigest()
    if actual_digest != expected_digest:
        raise ValueError("manifest bytes do not match the receipt manifest digest")
    try:
        manifest = json.loads(raw)
    except (UnicodeError, json.JSONDecodeError) as exc:
        raise ValueError(f"manifest is not valid JSON: {exc}") from exc
    descriptors = manifest.get("manifests") if isinstance(manifest, dict) else None
    expected = {
        "amd64": receipt["subjects"]["amd64"],
        "arm64": receipt["subjects"]["arm64"],
    }
    if not isinstance(descriptors, list) or len(descriptors) != 2:
        raise ValueError("manifest must contain exactly two platform descriptors")
    found: dict[str, str] = {}
    for item in descriptors:
        platform = item.get("platform", {}) if isinstance(item, dict) else {}
        if not isinstance(platform, dict) or platform.get("os") != "linux":
            raise ValueError("manifest descriptors must identify linux platforms")
        arch = platform.get("architecture")
        digest = item.get("digest") if isinstance(item, dict) else None
        if (
            not isinstance(arch, str)
            or arch not in expected
            or arch in found
            or not isinstance(digest, str)
            or not DIGEST.fullmatch(digest)
            or digest != expected[arch]
        ):
            raise ValueError("manifest descriptors do not match receipt subjects")
        found[arch] = digest
    if set(found) != set(expected):
        raise ValueError("manifest must contain amd64 and arm64 exactly once")


def verify(receipt_path: Path, manifest_path: Path | None) -> None:
    receipt = load_json(receipt_path)
    validate_receipt(receipt)
    if manifest_path is not None:
        validate_manifest(receipt, manifest_path)
    print("OK: sandbox-image receipt" + (" and manifest" if manifest_path else ""))


def check_workflow(path: Path) -> None:
    text = path.read_text(encoding="utf-8")
    if not re.search(r"^jobs:\s*$", text, re.MULTILINE) or not all(
        re.search(rf"^  {name}:\s*$", text, re.MULTILINE)
        for name in ("admit", "build", "manifest")
    ):
        raise ValueError("workflow must define admit, build, and manifest jobs")
    errors: list[str] = []
    lines = text.splitlines()
    for index, line in enumerate(lines):
        run = re.match(r"^(\s*)run:\s*(.*)$", line)
        if not run:
            continue
        indent = len(run.group(1))
        content = [run.group(2)]
        for following in lines[index + 1 :]:
            if following.strip() and len(following) - len(following.lstrip()) <= indent:
                break
            content.append(following)
        if any("${{" in item for item in content):
            errors.append(f"line {index + 1}: event expressions must not appear in run source")
    for number, match in enumerate(
        re.finditer(r"^\s+uses:\s*(\S+)(?:\s+#.*)?\s*$", text, re.MULTILINE), 1
    ):
        ref = match.group(1)
        if not ref.startswith("./") and not re.search(r"@[0-9a-f]{40}(?:\s|$)", ref):
            errors.append(f"action reference {number}: mutable or unpinned {ref}")

    for match in re.finditer(
        r"^(\s*)uses:\s*actions/checkout@[^\s]+(?:\s+#.*)?$", text, re.MULTILINE
    ):
        indent = len(match.group(1))
        block = []
        for line in text[match.end() :].splitlines():
            if line.strip() and len(line) - len(line.lstrip()) <= indent:
                break
            block.append(line)
        if not re.search(
            r"^\s+ref:\s*(?:refs/heads/main|\$\{\{\s*needs\.admit\.outputs\.sha\s*\}\})\s*$",
            "\n".join(block),
            re.MULTILINE,
        ):
            errors.append(
                f"line {text.count(chr(10), 0, match.start()) + 1}: "
                "checkout must name the admitted main ref or commit"
            )

    def job_block(name: str) -> str:
        start = re.search(rf"^  {name}:\s*$", text, re.MULTILINE)
        if start is None:
            return ""
        end = re.search(r"^  [A-Za-z0-9_-]+:\s*$", text[start.end() :], re.MULTILINE)
        return text[start.start() : start.end() + end.start() if end else len(text)]

    build = job_block("build")
    manifest = job_block("manifest")
    top_permissions = re.search(
        r"^permissions:\s*\n((?:^[ \t]+.*\n)*)", text, re.MULTILINE
    )
    if top_permissions and re.search(r"\bwrite\b", top_permissions.group(1)):
        errors.append("workflow: publication write permission must not be workflow-wide")
    if not re.search(r"^\s+environment:\s+sandbox-image-publication\s*$", manifest, re.MULTILINE):
        errors.append("manifest: protected publication environment is missing")
    if re.search(r"^\s+packages:\s+write\s*$", build, re.MULTILINE):
        errors.append("build: registry credentials are forbidden")
    if not re.search(r"^\s+packages:\s+write\s*$", manifest, re.MULTILINE):
        errors.append("manifest: publisher must declare narrow package permission")
    if re.search(r"^\s+uses:\s+actions/checkout@", manifest, re.MULTILINE):
        errors.append("manifest: publisher must not check out candidate source")
    if "concurrency:" not in text or "cancel-in-progress: false" not in text:
        errors.append("workflow: publication serialization is missing")
    for marker in (
        'if [[ -z "$t" && "$EVENT" == push ]]',
        "export LC_ALL=C",
        "GITHUB_RUN_ID",
        "GITHUB_RUN_ATTEMPT",
        "ref: refs/heads/main",
        "ref: ${{ needs.admit.outputs.sha }}",
        'manifest_ref="manifest-g$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT"',
        'if [[ "$sha" != "$EVENT_SHA" ]]',
        'echo "prior_digest=$prior" >> "$GITHUB_OUTPUT"',
        'if [[ "$now" != "$PRIOR_DIGEST" ]]',
        "docker://$IMAGE@$amd64_digest",
        "docker://$IMAGE@$arm64_digest",
        '"docker://$IMAGE@$child_digest"',
        'get("os") != "linux"',
        "recheck admitted publication tag identity",
        "sandbox-image-receipt.json",
        "verify pushed manifest by digest",
    ):
        if marker not in text:
            errors.append(f"workflow: missing generation/receipt control {marker!r}")
    if errors:
        raise ValueError("workflow policy failed:\n- " + "\n- ".join(errors))
    print("OK: sandbox-image workflow policy and YAML")


def self_test() -> None:
    valid = {
        "schema": 1,
        "repository": "owner/repo",
        "workflow": WORKFLOW,
        "tag": "v1.2-test",
        "source": {"commit": "a" * 40, "tree": "b" * 40},
        "workflow_sha": "c" * 40,
        "generation": {"run_id": "123", "run_attempt": "1"},
        "subjects": {
            "amd64": "sha256:" + "1" * 64,
            "arm64": "sha256:" + "2" * 64,
            "manifest": "sha256:" + "3" * 64,
        },
    }
    validate_receipt(valid)
    for candidate in (
        "",
        "-option",
        "bad tag",
        "a" * 65,
        "v1'\nrun",
        "$(touch /tmp/no)",
        "v1;touch /tmp/no",
        "v1\nrun",
        "${{ github.sha }}",
        "v1\u0430",
    ):
        try:
            validate_tag(candidate)
        except ValueError:
            pass
        else:
            raise AssertionError(f"accepted invalid tag: {candidate!r}")
    for candidate in ("v1", "A", "a_b.c-9", "9" * 64):
        assert validate_tag(candidate) == candidate

    workflow_path = Path(__file__).parents[1] / "workflows" / "sandbox-image.yml"
    workflow = workflow_path.read_text(encoding="utf-8")
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "sandbox-image.yml"
        path.write_text(
            workflow + "\n      - uses: actions/checkout@" + "a" * 40 + "\n",
            encoding="utf-8",
        )
        try:
            check_workflow(path)
        except ValueError as exc:
            if "checkout must name the admitted main ref or commit" not in str(exc):
                raise
        else:
            raise AssertionError("accepted an unbound source checkout")

    manifest = {
        "schemaVersion": 2,
        "manifests": [
            {
                "digest": valid["subjects"]["amd64"],
                "platform": {"os": "linux", "architecture": "amd64"},
            },
            {
                "digest": valid["subjects"]["arm64"],
                "platform": {"os": "linux", "architecture": "arm64"},
            },
        ],
    }
    raw = json.dumps(manifest, separators=(",", ":")).encode()
    valid["subjects"]["manifest"] = "sha256:" + hashlib.sha256(raw).hexdigest()
    validate_receipt(valid)
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "manifest.json"
        path.write_bytes(raw)
        validate_manifest(valid, path)
        path.write_bytes(raw + b" ")
        try:
            validate_manifest(valid, path)
        except ValueError:
            pass
        else:
            raise AssertionError("accepted manifest bytes with a mismatched digest")
        malformed = {
            "schemaVersion": 2,
            "manifests": [
                {
                    "digest": valid["subjects"]["amd64"],
                    "platform": {"os": "linux", "architecture": "amd64"},
                },
                {
                    "digest": valid["subjects"]["arm64"],
                    "platform": {"os": "windows", "architecture": "arm64"},
                },
            ],
        }
        path.write_text(json.dumps(malformed), encoding="utf-8")
        valid["subjects"]["manifest"] = "sha256:" + hashlib.sha256(path.read_bytes()).hexdigest()
        try:
            validate_manifest(valid, path)
        except ValueError:
            pass
        else:
            raise AssertionError("accepted a non-linux manifest descriptor")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)
    verify_parser = subparsers.add_parser("verify", help="verify an offline receipt")
    verify_parser.add_argument("receipt", type=Path)
    verify_parser.add_argument("--manifest", type=Path)
    workflow_parser = subparsers.add_parser("check-workflow", help="check publication policy")
    workflow_parser.add_argument("workflow", type=Path, nargs="?", default=Path(__file__).parents[1] / "workflows" / "sandbox-image.yml")
    subparsers.add_parser("self-test", help="exercise offline validation fixtures")
    args = parser.parse_args()
    try:
        if args.command == "verify":
            verify(args.receipt, args.manifest)
        elif args.command == "check-workflow":
            check_workflow(args.workflow)
        else:
            self_test()
            print("OK: sandbox-image offline validation fixtures")
    except (ValueError, OSError, AssertionError) as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
