#!/usr/bin/env python3
"""Turn a demo cast/video into a captioned, gently zoomed MP4."""

from __future__ import annotations

import argparse
import math
import shlex
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path


KINDS = {"caption", "key", "zoom"}


@dataclass(frozen=True)
class Cue:
    kind: str = ""
    start: float = 0.0
    end: float = 0.0
    text: str = ""
    zoom: float = 1.0
    pan_x: float = 0.5
    pan_y: float = 0.5


class RecipeError(ValueError):
    pass


def parse_recipe(path: Path) -> list[Cue]:
    cues: list[Cue] = []
    for line_number, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if not raw.strip() or raw.lstrip().startswith("#"):
            continue
        fields = raw.split("\t")
        if len(fields) != 4 or fields[0] not in KINDS:
            raise RecipeError(f"{path}:{line_number}: expected kind and three tab-separated fields")
        kind = fields[0]
        try:
            values = [float(value) for value in fields[1:3]]
        except ValueError as error:
            raise RecipeError(f"{path}:{line_number}: numeric fields are invalid") from error
        if not all(math.isfinite(value) for value in values):
            raise RecipeError(f"{path}:{line_number}: numeric fields must be finite")
        if kind == "zoom":
            try:
                pan_y = float(fields[3])
            except ValueError as error:
                raise RecipeError(f"{path}:{line_number}: zoom pan-y is invalid") from error
            if not math.isfinite(pan_y):
                raise RecipeError(f"{path}:{line_number}: zoom pan-y must be finite")
            zoom, pan_x = values
            if not 1.0 <= zoom <= 3.0:
                raise RecipeError(f"{path}:{line_number}: zoom must be between 1 and 3")
            if not 0.0 <= pan_x <= 1.0 or not 0.0 <= pan_y <= 1.0:
                raise RecipeError(f"{path}:{line_number}: pan values must be between 0 and 1")
            cues.append(Cue(kind, zoom=zoom, pan_x=pan_x, pan_y=pan_y))
            continue
        start, end = values
        if start < 0 or end <= start or not fields[3].strip():
            raise RecipeError(f"{path}:{line_number}: cue needs 0 <= start < end and text")
        cues.append(Cue(kind, start=start, end=end, text=fields[3].strip()))
    if sum(cue.kind == "zoom" for cue in cues) > 1:
        raise RecipeError(f"{path}: only one zoom row is supported")
    return cues


def parse_size(value: str) -> tuple[int, int]:
    try:
        width, height = (int(part) for part in value.lower().split("x"))
    except ValueError as error:
        raise RecipeError(f"size must be WxH, got {value!r}") from error
    if width < 320 or height < 180:
        raise RecipeError("size must be at least 320x180")
    return width, height


def filter_escape(text: str) -> str:
    return text.replace("\\", "\\\\").replace("'", "\\'").replace(":", "\\:")


def filter_quote(text: str) -> str:
    if "'" not in text:
        return f"'{filter_escape(text)}'"
    if '"' in text:
        raise RecipeError("filter values cannot contain both quote characters")
    escaped = text.replace("\\", "\\\\").replace(":", "\\:")
    return f'"{escaped}"'


def cue_text(cue: Cue) -> str:
    return cue.text if cue.kind == "caption" else f"KEY  {cue.text}"


def write_cue_files(cues: list[Cue], directory: Path) -> dict[int, Path]:
    files: dict[int, Path] = {}
    for index, cue in enumerate(cues):
        if cue.kind == "zoom":
            continue
        path = directory / f"cue-{index}.txt"
        path.write_text(cue_text(cue), encoding="utf-8")
        files[index] = path
    return files


def build_filter(
    cues: list[Cue],
    width: int,
    height: int,
    font_file: str | None,
    text_files: dict[int, Path],
) -> str:
    zoom = next((cue for cue in cues if cue.kind == "zoom"), Cue())
    filters = [
        f"scale={width}:{height}:force_original_aspect_ratio=decrease",
        f"pad={width}:{height}:(ow-iw)/2:(oh-ih)/2",
    ]
    if zoom.zoom > 1.0:
        filters.extend(
            [
                f"scale=ceil(iw*{zoom.zoom}/2)*2:ceil(ih*{zoom.zoom}/2)*2",
                f"crop={width}:{height}:x=(iw-ow)*{zoom.pan_x}:y=(ih-oh)*{zoom.pan_y}",
            ]
        )
    font = f"fontfile={filter_quote(font_file)}" if font_file else "font='DejaVu Sans'"
    for index, cue in enumerate(cues):
        if cue.kind == "zoom":
            continue
        colour = "white" if cue.kind == "caption" else "#ffe08a"
        position = "x=80:y=H-th-72" if cue.kind == "caption" else "x=W-tw-80:y=64"
        text_option = f"textfile={filter_quote(str(text_files[index]))}:expansion=none"
        filters.append(
            "drawtext="
            f"{font}:fontsize={42 if cue.kind == 'caption' else 36}:fontcolor={colour}:"
            f"{position}:box=1:boxcolor=black@0.70:boxborderw=24:"
            f"{text_option}:enable='between(t,{cue.start},{cue.end})'"
        )
    return ",".join(filters)


def ffmpeg_command(source: Path, output: Path, video_filter: str) -> list[str]:
    return [
        "ffmpeg",
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-i",
        str(source),
        "-vf",
        video_filter,
        "-map",
        "0:v:0",
        "-an",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-movflags",
        "+faststart",
        str(output),
    ]


def run(args: argparse.Namespace) -> int:
    recipe = Path(args.recipe)
    cues = parse_recipe(recipe)
    width, height = parse_size(args.size)
    source = Path(args.input)
    output = Path(args.output)
    if args.dry_run:
        source_label = "<temporary.gif>" if source.suffix.lower() == ".cast" else str(source)
        text_files = {
            index: Path("<temporary.cues>") / f"cue-{index}.txt"
            for index, cue in enumerate(cues)
            if cue.kind != "zoom"
        }
        video_filter = build_filter(cues, width, height, args.font_file, text_files)
        if source.suffix.lower() == ".cast":
            print(f"agg {shlex.quote(str(source))} <temporary.gif>")
        print(" ".join(shlex.quote(part) for part in ffmpeg_command(Path(source_label), output, video_filter)))
        return 0
    if not source.is_file():
        raise RecipeError(f"input does not exist: {source}")
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="thegn-demo-post-") as temporary:
        if source.suffix.lower() == ".cast":
            agg = shutil.which("agg")
            if agg is None:
                raise RecipeError("agg is required for .cast input (or pass a GIF/video)")
            rendered = Path(temporary) / "capture.gif"
            subprocess.run([agg, str(source), str(rendered)], check=True)
            source = rendered
        ffmpeg = shutil.which("ffmpeg")
        if ffmpeg is None:
            raise RecipeError("ffmpeg is required for post-processing")
        text_files = write_cue_files(cues, Path(temporary))
        video_filter = build_filter(cues, width, height, args.font_file, text_files)
        command = ffmpeg_command(source, output, video_filter)
        command[0] = ffmpeg
        subprocess.run(command, check=True)
    print(f"demo: wrote {output}")
    return 0


def selftest() -> int:
    recipe = Path(__file__).with_name("overlays.tsv")
    try:
        parsed = parse_recipe(recipe)
    except (OSError, RecipeError) as error:
        print(f"postprocess selftest failed: {error}", file=sys.stderr)
        return 1
    if [cue.kind for cue in parsed] != ["zoom", "caption", "key", "caption", "key"]:
        print("postprocess selftest failed: checked-in recipe shape changed", file=sys.stderr)
        return 1
    with tempfile.TemporaryDirectory(prefix="thegn-demo-recipe-selftest-") as directory:
        invalid = Path(directory) / "invalid.tsv"
        invalid.write_text("caption\tnan\t1\tbad\n", encoding="utf-8")
        try:
            parse_recipe(invalid)
        except RecipeError as error:
            if "finite" not in str(error):
                print("postprocess selftest failed: non-finite cue was misreported", file=sys.stderr)
                return 1
        else:
            print("postprocess selftest failed: non-finite cue was accepted", file=sys.stderr)
            return 1
    sample = [
        Cue("zoom", zoom=1.08, pan_x=0.5, pan_y=0.4),
        Cue("caption", start=0, end=2, text="A:B 100%"),
        Cue("key", start=0, end=1, text="Alt+W"),
    ]
    with tempfile.TemporaryDirectory(prefix="thegn-demo-selftest-") as directory:
        text_files = write_cue_files(sample, Path(directory))
        rendered = build_filter(sample, 1280, 720, None, text_files)
        checks = [
            "crop=1280:720",
            "drawtext=font='DejaVu Sans'",
            "textfile=",
            "expansion=none",
        ]
        file_contents = [path.read_text(encoding="utf-8") for path in text_files.values()]
    if any(check not in rendered for check in checks) or file_contents != ["A:B 100%", "KEY  Alt+W"]:
        print("postprocess selftest failed", file=sys.stderr)
        return 1
    print("postprocess selftest ok")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", help="an asciinema .cast, GIF, or video")
    parser.add_argument("--output", help="output MP4 path")
    parser.add_argument("--recipe", default=Path(__file__).with_name("overlays.tsv"))
    parser.add_argument("--size", default="1920x1080", help="output size (default: 1920x1080)")
    parser.add_argument("--font-file", help="optional font file for deterministic rendering")
    parser.add_argument("--dry-run", action="store_true", help="print external commands without running them")
    parser.add_argument("--selftest", action="store_true", help="run source-only filter checks")
    args = parser.parse_args(argv)
    if args.selftest:
        return selftest()
    if not args.input or not args.output:
        parser.error("--input and --output are required unless --selftest is used")
    try:
        return run(args)
    except (OSError, RecipeError, subprocess.CalledProcessError) as error:
        print(f"demo postprocess: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
