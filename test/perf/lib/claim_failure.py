#!/usr/bin/env python3
"""Write useful claim-run artifacts when a bounded stage fails."""

import json
import sys
from datetime import datetime, timezone
from pathlib import Path


def write_failure(outdir: Path, stage: str, status: int, binary: str, commit: str) -> None:
    artifacts = sorted(path.name for path in outdir.iterdir() if path.is_file())
    manifest = {
        "run_status": "failed",
        "run_date_utc": datetime.now(timezone.utc).isoformat().replace("+00:00", "Z"),
        "binary": binary,
        "checkout_commit": commit,
        "failed_stage": stage,
        "exit_code": status,
        "artifacts_written_before_failure": artifacts,
    }
    (outdir / "manifest.json").write_text(
        json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    summary = [
        "# Release performance claim run",
        "",
        "- Status: **failed**",
        f"- Failed stage: `{stage}` (exit {status})",
        f"- Binary: `{binary}`",
        f"- Checkout commit: `{commit}`",
        "- Later stages were skipped after this failure.",
        "",
        "Artifacts collected before failure:",
    ]
    summary.extend(f"- `{name}`" for name in artifacts)
    if not artifacts:
        summary.append("- None")
    (outdir / "summary.md").write_text("\n".join(summary) + "\n", encoding="utf-8")


if __name__ == "__main__":
    if len(sys.argv) != 6:
        raise SystemExit("usage: claim_failure.py OUTDIR STAGE EXIT_CODE BINARY COMMIT")
    write_failure(Path(sys.argv[1]), sys.argv[2], int(sys.argv[3]), sys.argv[4], sys.argv[5])
