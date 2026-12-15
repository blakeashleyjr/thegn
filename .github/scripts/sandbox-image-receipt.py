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
        re.finditer(r"^\s*(?:-\s+)?uses:\s*(\S+)(?:\s+#.*)?\s*$", text, re.MULTILINE), 1
    ):
        ref = match.group(1)
        if not ref.startswith("./") and not re.search(r"@[0-9a-f]{40}(?:\s|$)", ref):
            errors.append(f"action reference {number}: mutable or unpinned {ref}")

    def job_block(name: str) -> str:
        start = re.search(rf"^  {name}:\s*$", text, re.MULTILINE)
        if start is None:
            return ""
        end = re.search(r"^  [A-Za-z0-9_-]+:\s*$", text[start.end() :], re.MULTILINE)
        return text[start.start() : start.end() + end.start() if end else len(text)]

    def checkout_steps(block: str) -> list[tuple[int, str]]:
        block_lines = block.splitlines()
        steps_index = next(
            (i for i, line in enumerate(block_lines) if re.fullmatch(r"    steps:\s*", line)),
            None,
        )
        if steps_index is None:
            return []
        found: list[tuple[int, str]] = []
        step_start: int | None = None
        for index in range(steps_index + 1, len(block_lines) + 1):
            line = block_lines[index] if index < len(block_lines) else ""
            if index == len(block_lines) or re.match(r"^      -(?:\s|$)", line):
                if step_start is not None:
                    step = "\n".join(block_lines[step_start:index])
                    action = re.search(r"^\s*(?:-\s+)?uses:\s*(\S+)", step, re.MULTILINE)
                    if action and action.group(1).startswith("actions/checkout@"):
                        found.append((step_start + 1, step))
                step_start = index if index < len(block_lines) else None
        return found

    expected_checkout_refs = {
        "admit": "refs/heads/main",
        "build": "${{ needs.admit.outputs.sha }}",
    }
    job_names = re.findall(r"^  ([A-Za-z0-9_-]+):\s*$", text, re.MULTILINE)
    for job_name in job_names:
        block = job_block(job_name)
        checkouts = checkout_steps(block)
        expected_ref = expected_checkout_refs.get(job_name)
        if expected_ref is None and checkouts:
            errors.append(f"{job_name}: checkout is not permitted")
        elif expected_ref is not None and not checkouts:
            errors.append(f"{job_name}: expected admitted source checkout is missing")
        for line_number, step in checkouts:
            with_match = re.search(r"^(\s*)with:\s*$", step, re.MULTILINE)
            ref = None
            repository = None
            if with_match:
                child_indent = len(with_match.group(1)) + 2
                for setting in step[with_match.end() :].splitlines():
                    if setting.strip() and len(setting) - len(setting.lstrip()) < child_indent:
                        break
                    field = re.match(
                        rf"^\s{{{child_indent}}}(ref|repository):\s*(.*?)\s*$", setting
                    )
                    if field:
                        value = re.sub(r"\s+#.*$", "", field.group(2)).strip()
                        if field.group(1) == "ref":
                            ref = value
                        else:
                            repository = value
            if expected_ref is not None and ref != expected_ref:
                errors.append(
                    f"{job_name}: checkout at step line {line_number} must set "
                    f"with.ref to {expected_ref}"
                )
            if repository is not None and repository != "${{ github.repository }}":
                errors.append(
                    f"{job_name}: checkout at step line {line_number} must use "
                    "the workflow repository"
                )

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

    def reject_workflow(candidate: str, expected: str) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "sandbox-image.yml"
            path.write_text(candidate, encoding="utf-8")
            try:
                check_workflow(path)
            except ValueError as exc:
                if expected not in str(exc):
                    raise
            else:
                raise AssertionError(f"accepted workflow violating {expected}")

    check_workflow(workflow_path)
    unbound_build = workflow.replace(
        "  manifest:\n",
        "      - uses: actions/checkout@" + "a" * 40 + "\n  manifest:\n",
        1,
    )
    reject_workflow(
        unbound_build,
        "build: checkout at step line",
    )
    build_ref = "          ref: ${{ needs.admit.outputs.sha }}\n"
    assert workflow.count(build_ref) == 1
    reject_workflow(
        workflow.replace(build_ref, "", 1),
        "build: checkout at step line",
    )
    ref_in_env = workflow.replace(
        "        with:\n" + build_ref,
        "        with:\n          fetch-depth: 1\n        env:\n"
        "          EXPECTED_REF: ${{ needs.admit.outputs.sha }}\n",
        1,
    )
    reject_workflow(ref_in_env, "build: checkout at step line")
    foreign_repository = workflow.replace(
        "        with:\n" + build_ref,
        "        with:\n          repository: other/repo\n" + build_ref,
        1,
    )
    reject_workflow(foreign_repository, "must use the workflow repository")
    named_build = workflow.replace(
        "      - uses: actions/checkout@",
        "      - name: Check out admitted source\n"
        "        uses: actions/checkout@",
        1,
    )
    with tempfile.TemporaryDirectory() as directory:
        named_path = Path(directory) / "sandbox-image.yml"
        named_path.write_text(named_build, encoding="utf-8")
        try:
            check_workflow(named_path)
        except ValueError as exc:
            raise AssertionError(f"rejected named checkout step: {exc}") from exc
    publisher_checkout = workflow + (
        "      - name: Unapproved publisher checkout\n"
        "        uses: actions/checkout@" + "a" * 40 + "\n"
        "        with:\n          ref: refs/heads/main\n"
    )
    reject_workflow(publisher_checkout, "manifest: checkout is not permitted")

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
