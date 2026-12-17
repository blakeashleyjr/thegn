#!/usr/bin/env python3
"""Render the 15-20 s hero clip: captions, eased zoom/pan, key overlays,
highlight boxes and cursor emphasis, exported as MP4, WebM and GIF.

The timeline is test/demo/hero-timeline.tsv; the capture comes from
test/demo/hero-capture.sh. `--selftest` is hermetic: it never launches
thegn, muse, agg or ffmpeg for real.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import signal
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from itertools import pairwise
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
from postprocess import filter_quote

TIMELINE = HERE / "hero-timeline.tsv"
STEPS = HERE / "hero-steps.tsv"
CAPTURE = HERE / "hero-capture.sh"
MIN_SECONDS = 15.0
MAX_SECONDS = 20.0
# The core loop, in the order the clip must show it.
BEATS = ["open-repo", "worktree-tabs", "split-panes", "sandboxed-agent", "review-diff", "merge"]
# Key steps the shot list must contain in this order (one per interactive beat).
ORDERED_KEYS = ["alt+w", "alt+p", "alt+w", "alt+/", "ctrl+space"]
STEP_KINDS = {
    "wait",
    "key",
    "text",
    "pause",
    "snap",
    "manual",
    "assert-agent",
    "queue",
    "assert-merge",
    "cleanup",
}
CHORD = re.compile(
    r"^(?:(?:ctrl|alt|shift|super)\+)*"
    r"(?:[a-z0-9]|[/.,;\[\]`-]|enter|escape|space|tab|up|down|left|right|f[0-9]{1,2})$"
)
PRIVATE = re.compile(r"/home/|/Users/|C:\\\\Users|@(?!example\.invalid)[a-z0-9-]+\.[a-z]{2,}", re.IGNORECASE)
OUTPUTS = ("thegn-hero.mp4", "thegn-hero.webm", "thegn-hero.gif")


class HeroError(ValueError):
    pass


@dataclass(frozen=True)
class Caption:
    start: float
    end: float
    beat: str
    text: str


@dataclass(frozen=True)
class KeyCue:
    start: float
    end: float
    label: str


@dataclass(frozen=True)
class Camera:
    t: float
    zoom: float
    cx: float
    cy: float


@dataclass(frozen=True)
class Box:
    start: float
    end: float
    x: float
    y: float
    w: float
    h: float


@dataclass(frozen=True)
class CursorCue:
    start: float
    end: float
    x: float
    y: float


@dataclass
class Timeline:
    length: float = 0.0
    captions: list[Caption] = field(default_factory=list)
    keys: list[KeyCue] = field(default_factory=list)
    cameras: list[Camera] = field(default_factory=list)
    highlights: list[Box] = field(default_factory=list)
    cursors: list[CursorCue] = field(default_factory=list)


@dataclass(frozen=True)
class Step:
    kind: str
    arg: str
    note: str
    line: int


# Number of tab-separated fields after the kind, and which are numeric.
SHAPES = {
    "length": (1, 1),
    "caption": (4, 2),
    "key": (3, 2),
    "camera": (4, 4),
    "highlight": (6, 6),
    "cursor": (4, 4),
}


def _numbers(fields: list[str], count: int, where: str) -> list[float]:
    try:
        values = [float(value) for value in fields[:count]]
    except ValueError as error:
        raise HeroError(f"{where}: numeric fields are invalid") from error
    if not all(math.isfinite(value) for value in values):
        raise HeroError(f"{where}: numeric fields must be finite")
    return values


def _span(start: float, end: float, where: str) -> None:
    if start < 0 or end <= start:
        raise HeroError(f"{where}: needs 0 <= start < end")


def _unit(values: list[float], where: str) -> None:
    if not all(0.0 <= value <= 1.0 for value in values):
        raise HeroError(f"{where}: coordinates must be between 0 and 1")


def parse_timeline(text: str, name: str = "hero-timeline.tsv") -> Timeline:
    timeline = Timeline()
    lengths = 0
    for number, raw in enumerate(text.splitlines(), 1):
        if not raw.strip() or raw.lstrip().startswith("#"):
            continue
        where = f"{name}:{number}"
        kind, *fields = raw.split("\t")
        if kind not in SHAPES:
            raise HeroError(f"{where}: unknown kind {kind!r}")
        arity, numeric = SHAPES[kind]
        if len(fields) != arity:
            raise HeroError(f"{where}: {kind} expects {arity} tab-separated fields")
        values = _numbers(fields, numeric, where)
        if kind == "length":
            lengths += 1
            timeline.length = values[0]
        elif kind == "caption":
            _span(values[0], values[1], where)
            beat, caption = fields[2].strip(), fields[3].strip()
            if not beat or not caption:
                raise HeroError(f"{where}: caption needs a beat and text")
            timeline.captions.append(Caption(values[0], values[1], beat, caption))
        elif kind == "key":
            _span(values[0], values[1], where)
            if not fields[2].strip():
                raise HeroError(f"{where}: key overlay needs a label")
            timeline.keys.append(KeyCue(values[0], values[1], fields[2].strip()))
        elif kind == "camera":
            t, zoom, cx, cy = values
            if t < 0 or not 1.0 <= zoom <= 3.0:
                raise HeroError(f"{where}: camera needs t >= 0 and zoom between 1 and 3")
            _unit([cx, cy], where)
            timeline.cameras.append(Camera(t, zoom, cx, cy))
        elif kind == "highlight":
            start, end, x, y, w, h = values
            _span(start, end, where)
            _unit([x, y, w, h], where)
            if w <= 0 or h <= 0 or x + w > 1.0 + 1e-9 or y + h > 1.0 + 1e-9:
                raise HeroError(f"{where}: highlight box must fit inside the frame")
            timeline.highlights.append(Box(start, end, x, y, w, h))
        else:
            start, end, x, y = values
            _span(start, end, where)
            _unit([x, y], where)
            timeline.cursors.append(CursorCue(start, end, x, y))
    if lengths != 1:
        raise HeroError(f"{name}: exactly one length row is required")
    return timeline


def check_timeline(timeline: Timeline, text: str = "") -> list[str]:
    problems: list[str] = []
    length = timeline.length
    if not MIN_SECONDS <= length <= MAX_SECONDS:
        problems.append(f"length {length:g}s is outside {MIN_SECONDS:g}-{MAX_SECONDS:g}s")
    spans = [*timeline.captions, *timeline.keys, *timeline.highlights, *timeline.cursors]
    if any(cue.end > length + 1e-9 for cue in spans):
        problems.append("a cue ends after the clip length")
    beats = [caption.beat for caption in timeline.captions]
    if beats != BEATS:
        problems.append(f"caption beats must be {BEATS}, got {beats}")
    for before, after in pairwise(timeline.captions):
        if after.start < before.end - 1e-9:
            problems.append(f"captions overlap: {before.beat} and {after.beat}")
    cameras = timeline.cameras
    if not cameras or cameras[0].t != 0.0:
        problems.append("the first camera keyframe must be at t=0")
    if any(b.t <= a.t for a, b in pairwise(cameras)):
        problems.append("camera keyframes must be strictly increasing")
    if cameras and cameras[-1].t > length + 1e-9:
        problems.append("a camera keyframe is after the clip length")
    if not any(camera.zoom > 1.0 for camera in cameras):
        problems.append("the camera never zooms in")
    if not timeline.keys or not timeline.highlights or not timeline.cursors:
        problems.append("key overlays, highlight boxes and cursor emphasis are all required")
    if text and PRIVATE.search(text):
        problems.append("timeline names a personal path or address")
    return problems


def parse_steps(text: str, name: str = "hero-steps.tsv") -> list[Step]:
    steps: list[Step] = []
    for number, raw in enumerate(text.splitlines(), 1):
        if not raw.strip() or raw.lstrip().startswith("#"):
            continue
        fields = raw.split("\t")
        if len(fields) not in (2, 3):
            raise HeroError(f"{name}:{number}: expected 2 or 3 tab-separated columns")
        kind, arg = fields[0].strip(), fields[1].strip()
        note = fields[2].strip() if len(fields) == 3 else ""
        if kind not in STEP_KINDS:
            raise HeroError(f"{name}:{number}: unknown kind {kind!r}")
        if kind == "pause" and (
            re.fullmatch(r"[0-9]{1,5}", arg) is None or int(arg) > 60000
        ):
            raise HeroError(f"{name}:{number}: pause must be an integer from 0 to 60000")
        if kind == "wait" and len(arg) < 4:
            raise HeroError(f"{name}:{number}: wait text must be at least 4 characters")
        if kind == "key" and CHORD.fullmatch(arg) is None:
            raise HeroError(f"{name}:{number}: invalid key chord {arg!r}")
        if kind == "manual" and not arg:
            raise HeroError(f"{name}:{number}: manual instruction is empty")
        if kind == "snap" and (
            re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,79}", arg) is None
            or arg in {".", ".."}
        ):
            raise HeroError(f"{name}:{number}: snapshot name must be a safe basename")
        if kind in {"assert-agent", "queue", "assert-merge"} and arg != "-":
            raise HeroError(f"{name}:{number}: {kind} takes '-' as its argument")
        steps.append(Step(kind, arg, note, number))
    return steps


def check_steps(steps: list[Step], text: str = "") -> list[str]:
    problems: list[str] = []
    keys = iter([step.arg for step in steps if step.kind == "key"])
    for wanted in ORDERED_KEYS:
        if not any(key == wanted for key in keys):
            problems.append(f"missing ordered hero key: {wanted}")
            break
    if not steps or steps[-1].kind != "cleanup":
        problems.append("last step must be cleanup")
    if sum(step.kind == "cleanup" for step in steps) != 1:
        problems.append("exactly one cleanup step is required")
    kinds = [step.kind for step in steps]
    if (
        kinds.count("assert-agent") != 1
        or kinds.count("queue") != 1
        or kinds.count("assert-merge") != 1
    ):
        problems.append("exactly one agent assertion, queue, and merge assertion are required")
    elif kinds.count("cleanup") == 1 and not (
        kinds.index("assert-agent") < kinds.index("queue")
        < kinds.index("assert-merge") < kinds.index("cleanup")
    ):
        problems.append("agent and merge assertions must surround queue before cleanup")
    review_index = next(
        (i for i, step in enumerate(steps) if step.kind == "key" and step.arg == "alt+/"),
        len(steps),
    )
    if "assert-agent" in kinds and kinds.index("assert-agent") > review_index:
        problems.append("agent commit must be asserted before diff review")
    if text and PRIVATE.search(text):
        problems.append("steps name a personal path or address")
    return problems


def eased(points: list[tuple[float, float]], var: str) -> str:
    """Piecewise smoothstep between keyframes, as an ffmpeg expression in `var`."""
    if len(points) == 1:
        return f"{points[0][1]:g}"
    expression = f"{points[-1][1]:g}"
    for (t0, v0), (t1, v1) in reversed(list(pairwise(points))):
        if v0 == v1:
            segment = f"{v0:g}"
        else:
            u = f"(({var})-{t0:g})/{t1 - t0:g}"
            segment = f"{v0:g}+({v1 - v0:g})*({u})*({u})*(3-2*({u}))"
        expression = f"if(lt({var},{t1:g}),{segment},{expression})"
    return expression


def write_text_files(timeline: Timeline, directory: Path) -> list[Path]:
    paths = []
    for index, label in enumerate(
        [caption.text for caption in timeline.captions] + [f" {key.label} " for key in timeline.keys]
    ):
        path = directory / f"hero-text-{index}.txt"
        path.write_text(label, encoding="utf-8")
        paths.append(path)
    return paths


def build_filter(
    timeline: Timeline,
    width: int,
    height: int,
    fps: int,
    font_file: str | None,
    text_files: list[Path],
) -> str:
    enable = lambda start, end: f"enable='between(t,{start:g},{end:g})'"
    filters = [
        f"fps={fps}",
        f"scale={width}:{height}:force_original_aspect_ratio=decrease",
        f"pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=0x0d1117",
    ]
    # Highlights and cursor halos are drawn in source space, before the camera,
    # so they stay pinned to the UI they mark while the frame zooms.
    for box in timeline.highlights:
        geometry = f"x=iw*{box.x:g}:y=ih*{box.y:g}:w=iw*{box.w:g}:h=ih*{box.h:g}"
        filters.append(f"drawbox={geometry}:color=0xffcc33@0.12:t=fill:{enable(box.start, box.end)}")
        filters.append(f"drawbox={geometry}:color=0xffcc33@0.95:t=6:{enable(box.start, box.end)}")
    for cursor in timeline.cursors:
        geometry = (
            f"x=iw*{cursor.x:g}-iw*0.018:y=ih*{cursor.y:g}-ih*0.03:w=iw*0.036:h=ih*0.06"
        )
        filters.append(f"drawbox={geometry}:color=0xff5fa2@0.35:t=fill:{enable(cursor.start, cursor.end)}")
        filters.append(f"drawbox={geometry}:color=0xff5fa2@0.95:t=3:{enable(cursor.start, cursor.end)}")
    # Upscale first so zoompan's integer crop offsets do not visibly jitter.
    var = f"on/{fps}"
    zoom = eased([(camera.t, camera.zoom) for camera in timeline.cameras], var)
    cx = eased([(camera.t, camera.cx) for camera in timeline.cameras], var)
    cy = eased([(camera.t, camera.cy) for camera in timeline.cameras], var)
    filters.append(f"scale={width * 2}:{height * 2}:flags=lanczos")
    filters.append(
        f"zoompan=z='{zoom}'"
        f":x='max(0,min(iw-iw/zoom,({cx})*iw-iw/zoom/2))'"
        f":y='max(0,min(ih-ih/zoom,({cy})*ih-ih/zoom/2))'"
        f":d=1:s={width}x{height}:fps={fps}"
    )
    font = f"fontfile={filter_quote(font_file)}" if font_file else "font='DejaVu Sans'"
    captions = len(timeline.captions)
    for index, caption in enumerate(timeline.captions):
        filters.append(
            f"drawtext={font}:fontsize={height // 18}:fontcolor=white:"
            f"x=(W-tw)/2:y=H-th-{height // 12}:box=1:boxcolor=0x0d1117@0.78:boxborderw={height // 40}:"
            f"textfile={filter_quote(str(text_files[index]))}:expansion=none:"
            f"{enable(caption.start, caption.end)}"
        )
    for index, key in enumerate(timeline.keys):
        filters.append(
            f"drawtext={font}:fontsize={height // 24}:fontcolor=0x0d1117:"
            f"x=W-tw-{width // 24}:y={height // 18}:box=1:boxcolor=0xffe08a@0.95:boxborderw={height // 60}:"
            f"textfile={filter_quote(str(text_files[captions + index]))}:expansion=none:"
            f"{enable(key.start, key.end)}"
        )
    filters.append("format=yuv420p")
    return ",".join(filters)


def commands(
    source: Path,
    out_dir: Path,
    video_filter: str,
    length: float,
    start: float,
) -> list[list[str]]:
    mp4, webm, gif = (out_dir / name for name in OUTPUTS)
    seek = ["-ss", f"{start:g}"] if start > 0 else []
    quiet = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y"]
    return [
        [*quiet, *seek, "-i", str(source), "-t", f"{length:g}", "-vf", video_filter,
         "-map", "0:v:0", "-an", "-c:v", "libx264", "-preset", "slow", "-crf", "20",
         "-pix_fmt", "yuv420p", "-movflags", "+faststart", str(mp4)],
        [*quiet, "-i", str(mp4), "-an", "-c:v", "libvpx-vp9", "-b:v", "0", "-crf", "38",
         "-row-mt", "1", str(webm)],
        [*quiet, "-i", str(mp4), "-vf",
         ("fps=12,scale=960:-2:flags=lanczos,split[a][b];"
          "[a]palettegen=max_colors=96:stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=4"),
         "-loop", "0", str(gif)],
    ]


def probe(path: Path) -> tuple[float, int, int]:
    result = subprocess.run(
        ["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries",
         "stream=width,height:format=duration", "-of", "json", str(path)],
        check=True, capture_output=True, text=True,
    )
    data = json.loads(result.stdout)
    stream = data["streams"][0]
    return float(data["format"]["duration"]), int(stream["width"]), int(stream["height"])


def verify_outputs(out_dir: Path, length: float, width: int, height: int) -> list[str]:
    problems: list[str] = []
    for name in OUTPUTS:
        path = out_dir / name
        if not path.is_file() or path.stat().st_size == 0:
            problems.append(f"{name}: missing")
            continue
        duration, w, h = probe(path)
        if not MIN_SECONDS - 0.25 <= duration <= MAX_SECONDS + 0.25 or abs(duration - length) > 0.5:
            problems.append(f"{name}: duration {duration:.2f}s, expected {length:g}s")
        if name.endswith(".gif"):
            if w != 960:
                problems.append(f"{name}: width {w}, expected 960")
        elif (w, h) != (width, height):
            problems.append(f"{name}: {w}x{h}, expected {width}x{height}")
    return problems


def parse_size(value: str) -> tuple[int, int]:
    try:
        width, height = (int(part) for part in value.lower().split("x"))
    except ValueError as error:
        raise HeroError(f"size must be WxH, got {value!r}") from error
    if width < 640 or height < 360 or width % 2 or height % 2:
        raise HeroError("size must be even and at least 640x360")
    return width, height


def load_committed() -> tuple[Timeline, list[str]]:
    text = TIMELINE.read_text(encoding="utf-8")
    timeline = parse_timeline(text)
    steps_text = STEPS.read_text(encoding="utf-8")
    problems = check_timeline(timeline, text) + check_steps(parse_steps(steps_text), steps_text)
    return timeline, problems


def render(args: argparse.Namespace) -> int:
    timeline, problems = load_committed() if args.timeline is None else (None, [])
    if args.timeline is not None:
        text = Path(args.timeline).read_text(encoding="utf-8")
        timeline = parse_timeline(text, str(args.timeline))
        problems = check_timeline(timeline, text)
    if problems:
        raise HeroError("; ".join(problems))
    assert timeline is not None
    width, height = parse_size(args.size)
    source = Path(args.input)
    out_dir = Path(args.out_dir)
    is_cast = source.suffix.lower() == ".cast"
    agg_command = ["agg", "--idle-time-limit", "1", "--speed", f"{args.speed:g}", str(source)]
    if args.dry_run:
        files = [Path("<cues>") / f"hero-text-{i}.txt" for i in range(len(timeline.captions) + len(timeline.keys))]
        video_filter = build_filter(timeline, width, height, args.fps, args.font_file, files)
        rendered = Path("<capture.gif>") if is_cast else source
        if is_cast:
            print(" ".join(shlex.quote(part) for part in [*agg_command, str(rendered)]))
        for command in commands(rendered, out_dir, video_filter, timeline.length, args.start):
            print(" ".join(shlex.quote(part) for part in command))
        return 0
    if not source.is_file():
        raise HeroError(f"input does not exist: {source}")
    for tool in ("ffmpeg", "ffprobe", *(["agg"] if is_cast else [])):
        if shutil.which(tool) is None:
            raise HeroError(f"{tool} is required on PATH")
    out_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="thegn-hero-") as temporary:
        if is_cast:
            rendered = Path(temporary) / "capture.gif"
            subprocess.run([*agg_command, str(rendered)], check=True)
            source = rendered
        files = write_text_files(timeline, Path(temporary))
        video_filter = build_filter(timeline, width, height, args.fps, args.font_file, files)
        for command in commands(source, out_dir, video_filter, timeline.length, args.start):
            subprocess.run(command, check=True)
    problems = verify_outputs(out_dir, timeline.length, width, height)
    if problems:
        raise HeroError("; ".join(problems))
    for name in OUTPUTS:
        print(f"hero: wrote {out_dir / name}")
    return 0


# --- selftest -------------------------------------------------------------

STUB_MUSE = """#!/bin/sh
printf 'STUB-MUSE:%s\\n' "$*" >&2
if [ -n "${THEGN_CONFIG_DIR:-}${THEGN_DIR:-}${BASH_ENV:-}${GIT_DIR:-}" ] || \\
  [ -n "${GIT_CONFIG_COUNT:-}${SSH_AUTH_SOCK:-}${GH_TOKEN:-}${OPENAI_API_KEY:-}${ENV:-}" ]; then
  printf 'STUB-ENV-LEAK\\n' >&2
  exit 91
fi
case "$1 $2" in
"session open") : >"$MUSE_SOCKET.started" ;;
"session wait")
  case "$*" in *WAIT_FOR_SIGNAL*) : >"$MUSE_SOCKET.waiting"; /bin/sleep 30 ;; esac
  ;;
"session snap") printf 'stub frame\\n' ;;
"session trace")
  out=""
  while [ $# -gt 0 ]; do
    [ "$1" = "--out" ] && out=$2
    shift
  done
  mkdir -p "$out" && printf '{"version": 2, "width": 132, "height": 36}\\n' >"$out/output.cast"
  ;;
esac
exit 0
"""
STUB_THEGN = """#!/bin/sh
[ "$1 $2" = "daemon stop" ] && printf 'no thegn pane daemon is running\\n'
exit 0
"""


def expected_muse_calls(steps: list[Step], out: Path) -> list[str]:
    calls: list[str] = []
    for step in steps:
        if step.kind == "wait":
            calls.append(f"session wait hero --visible {step.arg} --timeout-ms {step.note or 15000}")
        elif step.kind == "key":
            calls.append(f"session send hero --key {step.arg}")
        elif step.kind == "text":
            calls.append(f"session send hero --text {step.arg} --key enter")
        elif step.kind == "snap":
            calls.append("session snap hero")
        elif step.kind == "cleanup":
            calls.append(f"session trace hero --out {out}/trace")
            calls.append("session close hero")
            calls.append("serve --stop")
    return calls


def stubbed_capture(failures: list[str]) -> None:
    """Run hero-capture.sh against stub muse/thegn and check the call order."""
    bash, git = shutil.which("bash"), shutil.which("git")
    if bash is None or git is None:
        failures.append("stubbed-muse-capture-order (bash and git are required)")
        return
    with tempfile.TemporaryDirectory(prefix="thegn-hero-selftest-") as directory:
        base = Path(directory)
        stubs, home, out, origin = base / "stubs", base / "home", base / "out", base / "origin"
        for path in (stubs, home, origin):
            path.mkdir()
        for name, body in (("muse", STUB_MUSE), ("thegn", STUB_THEGN), ("sleep", "#!/bin/sh\nexit 0\n")):
            (stubs / name).write_text(body, encoding="utf-8")
            (stubs / name).chmod(0o755)
        caller_startup = base / "caller-bash-env"
        caller_startup_marker = base / "caller-bash-env-sourced"
        caller_startup.write_text(
            f"touch {shlex.quote(str(caller_startup_marker))}\n", encoding="utf-8"
        )
        git_env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(home),
            "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_SYSTEM": os.devnull,
            "GIT_AUTHOR_NAME": "demo", "GIT_AUTHOR_EMAIL": "demo@example.invalid",
            "GIT_COMMITTER_NAME": "demo", "GIT_COMMITTER_EMAIL": "demo@example.invalid",
        }
        (origin / "README.md").write_text("fixture\n", encoding="utf-8")
        for command in (["init", "-q", "-b", "main"], ["add", "README.md"],
                        ["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"], ["tag", "v1"]):
            subprocess.run([git, "-C", str(origin), *command], env=git_env, check=True, capture_output=True)
        env = {
            "PATH": f"{stubs}{os.pathsep}{os.environ.get('PATH', '/usr/bin:/bin')}",
            "HOME": str(home), "TMPDIR": str(base),
            "THEGN_CONFIG_DIR": "/caller/private-config",
            "THEGN_DIR": "/caller/private-root", "BASH_ENV": str(caller_startup),
            "GIT_DIR": "/caller/private-git",
            "GIT_CONFIG_GLOBAL": "/caller/gitconfig", "GIT_CONFIG_COUNT": "1",
            "SSH_AUTH_SOCK": "/caller/ssh-agent", "GH_TOKEN": "caller-token",
            "OPENAI_API_KEY": "caller-api-key", "ENV": "/caller/shell-env",
            "GIT_CONFIG_SYSTEM": os.devnull,
        }
        stub_steps = base / "normal-steps.tsv"
        stub_steps.write_text("wait\tNORMAL\t20000\ncleanup\t-\t-\n", encoding="utf-8")
        for label, contents in (
            ("pause", "pause\t100000000\t-\n"),
            ("snap", "snap\t../outside\t-\n"),
        ):
            custom_steps = base / f"invalid-{label}.tsv"
            custom_steps.write_text(contents, encoding="utf-8")
            rejected = subprocess.run(
                [
                    bash,
                    "-p",
                    str(CAPTURE),
                    "--steps",
                    str(custom_steps),
                    "--bin",
                    str(stubs / "thegn"),
                ],
                env=env,
                text=True,
                capture_output=True,
                check=False,
                cwd=ROOT,
            )
            if rejected.returncode == 0 or "STUB-MUSE:" in rejected.stderr:
                failures.append(f"capture-rejects-custom-{label}")
        result = subprocess.run(
            [bash, "-p", str(CAPTURE), "--no-prompt", "--out", str(out), "--steps", str(stub_steps), "--bin", str(stubs / "thegn"),
             "--repo", f"file://{origin}", "--rev", "v1"],
            env=env, text=True, capture_output=True, check=False, cwd=ROOT,
        )
        if result.returncode != 0:
            if "STUB-ENV-LEAK" in result.stderr:
                failures.append("stubbed-capture-clean-environment")
                return
            failures.append(f"stubbed-muse-capture-order (driver exited {result.returncode}: {result.stderr.strip()})")
            return
        calls = [
            line.removeprefix("STUB-MUSE:")
            for line in (result.stdout + result.stderr).splitlines()
            if line.startswith("STUB-MUSE:")
        ]
        if not calls or not calls[0].startswith("session open --name hero "):
            failures.append("stubbed-muse-capture-order (session open must come first)")
            return
        opened = calls[0]
        steps = parse_steps(stub_steps.read_text(encoding="utf-8"))
        if calls[1:] != expected_muse_calls(steps, out.resolve()):
            failures.append("stubbed-muse-capture-order")
        if f"HOME={home}" in opened or "HOME=" not in opened:
            failures.append("stubbed-capture-clean-room-home")
        clean_room = re.search(r"--cwd (\S+)/repo ", opened)
        if clean_room is None or Path(clean_room.group(1)).exists():
            failures.append("stubbed-capture-clean-room-removed")
        if not (out / "trace" / "output.cast").is_file():
            failures.append("stubbed-capture-writes-cast")
        if caller_startup_marker.exists():
            failures.append("capture-shell-startup-isolation")

        signal_steps = base / "signal-steps.tsv"
        signal_steps.write_text("wait\tWAIT_FOR_SIGNAL\t20000\n", encoding="utf-8")
        signal_out = base / "signal-out"
        signal_result = subprocess.Popen(
            [
                bash,
                "-p",
                str(CAPTURE),
                "--no-prompt",
                "--out",
                str(signal_out),
                "--steps",
                str(signal_steps),
                "--bin",
                str(stubs / "thegn"),
                "--repo",
                f"file://{origin}",
                "--rev",
                "v1",
            ],
            env=env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd=ROOT,
            start_new_session=True,
        )
        marker = None
        for _ in range(200):
            # Signal only once the driver is inside the long wait step: the session-open marker alone races
            # the driver issuing `session wait`, and a SIGTERM before it drops that call from the order.
            marker = next(base.glob("*/muse.sock.waiting"), None)
            if marker is not None or signal_result.poll() is not None:
                break
            time.sleep(0.025)
        if marker is None:
            signal_result.kill()
            signal_result.communicate()
            failures.append("stubbed-capture-signal-cleanup (session did not open)")
        else:
            os.killpg(signal_result.pid, signal.SIGTERM)
            try:
                signal_stdout, signal_stderr = signal_result.communicate(timeout=10)
            except subprocess.TimeoutExpired:
                signal_result.kill()
                signal_result.communicate()
                failures.append("stubbed-capture-signal-cleanup (driver did not exit)")
            else:
                signal_calls = [
                    line.removeprefix("STUB-MUSE:")
                    for line in (signal_stdout + signal_stderr).splitlines()
                    if line.startswith("STUB-MUSE:")
                ]
                expected = [
                    call for call in signal_calls if call.startswith("session open")
                ] + [
                    "session wait hero --visible WAIT_FOR_SIGNAL --timeout-ms 20000",
                    f"session trace hero --out {signal_out.resolve()}/trace-partial",
                    "session close hero",
                    "serve --stop",
                ]
                if signal_calls != expected:
                    failures.append("stubbed-capture-signal-cleanup-order")
                if not (signal_out / "trace-partial" / "output.cast").is_file():
                    failures.append("stubbed-capture-signal-traces-before-close")
                if marker.parent.exists():
                    failures.append("stubbed-capture-signal-removes-runtime")


def fixture_execution(failures: list[str]) -> None:
    """Check the fixture shell flags and that its agent can make a real commit."""
    bash, git = shutil.which("bash"), shutil.which("git")
    if bash is None or git is None:
        failures.append("fixture-shell-and-agent-commit (bash and git are required)")
        return
    with tempfile.TemporaryDirectory(prefix="thegn-hero-fixture-selftest-") as directory:
        repo = Path(directory)
        fixtures = repo / ".hero-fixtures"
        fixtures.mkdir()
        shell = fixtures / "herosh"
        agent = fixtures / "demo-agent"
        shutil.copy2(HERE / "fixtures" / "herosh", shell)
        shutil.copy2(HERE / "fixtures" / "demo-agent", agent)
        shell.chmod(0o755)
        agent.chmod(0o755)
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": str(repo / "home"),
            "GIT_CONFIG_GLOBAL": str(fixtures / "gitconfig"),
            "GIT_CONFIG_SYSTEM": os.devnull,
        }
        (repo / "home").mkdir()
        (fixtures / "gitconfig").write_text(
            "[user]\nname = demo\nemail = demo@example.invalid\n", encoding="utf-8"
        )
        for flag in ("-c", "-lc"):
            try:
                result = subprocess.run(
                    [str(shell), flag, "printf shell-invocation-ok"],
                    cwd=repo,
                    env=env,
                    check=True,
                    capture_output=True,
                    text=True,
                )
                if result.stdout != "shell-invocation-ok":
                    failures.append(f"fixture-shell-{flag}")
            except (OSError, subprocess.CalledProcessError):
                failures.append(f"fixture-shell-{flag}")
        (repo / "README.md").write_text("fixture\n", encoding="utf-8")
        for args in (
            ["init", "-q", "-b", "main"],
            ["add", "README.md", ".hero-fixtures"],
            ["-c", "commit.gpgsign=false", "commit", "-q", "-m", "fixture"],
        ):
            subprocess.run([git, "-C", str(repo), *args], env=env, check=True, capture_output=True)
        try:
            result = subprocess.run(
                [str(agent)],
                cwd=repo,
                env=env,
                check=True,
                capture_output=True,
                text=True,
            )
            commit = subprocess.run(
                [git, "-C", str(repo), "log", "-1", "--format=%s"],
                env=env,
                check=True,
                capture_output=True,
                text=True,
            ).stdout.strip()
            content = subprocess.run(
                [git, "-C", str(repo), "show", "HEAD:README.md"],
                env=env,
                check=True,
                capture_output=True,
                text=True,
            ).stdout
            if "ready for review" not in result.stdout or commit != "docs: point to the changelog":
                failures.append("fixture-agent-commit-before-review")
            if "See CHANGELOG.md for release notes." not in content:
                failures.append("fixture-agent-commit-content")
        except (OSError, subprocess.CalledProcessError):
            failures.append("fixture-agent-commit-before-review")


def selftest() -> list[str]:
    failures: list[str] = []
    try:
        timeline, problems = load_committed()
    except (OSError, HeroError) as error:
        return [f"committed-hero-files ({error})"]
    if problems:
        failures.append(f"committed-hero-files ({'; '.join(problems)})")

    def expect(label: str, text: str, fragment: str) -> None:
        try:
            problems = check_timeline(parse_timeline(text), text)
        except HeroError as error:
            problems = [str(error)]
        if not any(fragment in problem for problem in problems):
            failures.append(label)

    base = TIMELINE.read_text(encoding="utf-8")
    expect("too-long", base.replace("length\t18.0", "length\t25.0"), "outside")
    expect("cue-after-end", base + "key\t17.5\t19.0\tAlt+X\n", "after the clip length")
    expect("beats-out-of-order", base.replace("\tmerge\t", "\tmerged\t"), "caption beats")
    expect("caption-overlap", base.replace("caption\t2.6\t5.4", "caption\t2.0\t5.4"), "overlap")
    expect("camera-not-at-zero", base.replace("camera\t0.0\t", "camera\t0.5\t", 1), "t=0")
    expect("camera-order", base + "camera\t17.5\t1.0\t0.5\t0.5\n", "strictly increasing")
    expect("box-outside-frame", base + "highlight\t1\t2\t0.9\t0.1\t0.2\t0.1\n", "fit inside")
    expect("non-finite", base + "cursor\tnan\t1\t0.5\t0.5\n", "finite")
    expect("two-lengths", base + "length\t16\n", "exactly one length")
    expect("personal-path", base + "caption\t17\t18\tmerge\t/home/someone\n", "personal path")
    steps_text = STEPS.read_text(encoding="utf-8")
    if not any("alt+/" in p for p in check_steps(parse_steps(steps_text.replace("key\talt+/", "key\talt+.")))):
        failures.append("steps-missing-review-key")
    if not any("cleanup" in p for p in check_steps(parse_steps(steps_text.replace("cleanup\t-\t-\n", "")))):
        failures.append("steps-last-cleanup")
    try:
        parse_steps("key\talt+not-a-key\t-\n")
        failures.append("steps-bad-chord")
    except HeroError:
        pass
    for label, custom in (
        ("steps-invalid-pause", "pause\t100000000\t-\ncleanup\t-\t-\n"),
        ("steps-snapshot-traversal", "snap\t../outside\t-\ncleanup\t-\t-\n"),
    ):
        try:
            parse_steps(custom)
            failures.append(label)
        except HeroError:
            pass

    if eased([(0.0, 1.0)], "T") != "1":
        failures.append("eased-single-keyframe")
    expression = eased([(0.0, 1.0), (2.0, 1.5)], "T")
    if "(3-2*" not in expression or not expression.startswith("if(lt(T,2),"):
        failures.append("eased-smoothstep")
    with tempfile.TemporaryDirectory(prefix="thegn-hero-filter-") as directory:
        files = write_text_files(timeline, Path(directory))
        rendered = build_filter(timeline, 1920, 1080, 30, None, files)
        contents = [path.read_text(encoding="utf-8") for path in files]
    for fragment in ("zoompan=z='", "drawbox=", "t=fill", "drawtext=", "expansion=none", "s=1920x1080"):
        if fragment not in rendered:
            failures.append(f"filter-has-{fragment}")
    if contents[: len(BEATS)] != [caption.text for caption in timeline.captions]:
        failures.append("caption-text-files")
    planned = commands(Path("in.gif"), Path("out"), rendered, timeline.length, 0)
    if [command[-1] for command in planned] != [str(Path("out") / name) for name in OUTPUTS]:
        failures.append("exports-mp4-webm-gif")
    if "-t" not in planned[0] or planned[0][planned[0].index("-t") + 1] != f"{timeline.length:g}":
        failures.append("mp4-trimmed-to-length")
    fixture_execution(failures)
    stubbed_capture(failures)
    return failures


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--input", help="the hero capture: an asciinema .cast, GIF or video")
    parser.add_argument("--out-dir", help="directory for thegn-hero.mp4/.webm/.gif")
    parser.add_argument("--timeline", help="override test/demo/hero-timeline.tsv")
    parser.add_argument("--start", type=float, default=0.0, help="seconds to skip into the rendered capture")
    parser.add_argument("--speed", type=float, default=1.0, help="agg playback speed for .cast input")
    parser.add_argument("--size", default="1920x1080")
    parser.add_argument("--fps", type=int, default=30)
    parser.add_argument("--font-file", help="optional font file for deterministic text")
    parser.add_argument("--dry-run", action="store_true", help="print the external commands only")
    parser.add_argument("--check", action="store_true", help="validate the committed timeline and steps")
    parser.add_argument("--selftest", action="store_true", help="hermetic checks with stubbed muse")
    args = parser.parse_args(argv)
    if args.selftest:
        failures = selftest()
        for label in failures:
            print(f"FAIL {label}", file=sys.stderr)
        if failures:
            return 1
        print("hero selftest ok")
        return 0
    try:
        if args.check:
            timeline, problems = load_committed()
            if problems:
                raise HeroError("; ".join(problems))
            print(f"hero timeline ok ({timeline.length:g}s, {len(timeline.captions)} beats)")
            return 0
        if not args.input or not args.out_dir:
            parser.error("--input and --out-dir are required unless --check or --selftest is used")
        return render(args)
    except (OSError, HeroError, subprocess.CalledProcessError) as error:
        print(f"hero: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
