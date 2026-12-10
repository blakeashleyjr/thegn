#!/usr/bin/env python3
"""Render the deterministic, privacy-safe launch stills with Chromium."""

from __future__ import annotations

import shutil
import subprocess
import sys
import tempfile
from html import escape
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "docs/assets/demo"
BG, PANEL, PANEL2 = "#151824", "#1d2130", "#181b28"
FG, DIM, TEAL, PINK, AMBER = "#e5e7ef", "#737b91", "#73e0d0", "#ff7584", "#f4bb73"


def t(x: int, y: int, value: str, color: str = FG, size: int = 18, weight: str = "400") -> str:
    return f'<text x="{x}" y="{y}" fill="{color}" font-size="{size}px" font-weight="{weight}">{escape(value)}</text>'


def box(x: int, y: int, w: int, h: int, fill: str, stroke: str = "none", radius: int = 0) -> str:
    return f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{radius}" fill="{fill}" stroke="{stroke}"/>'


def terminal(title: str, center: list[str], right_title: str, right: list[str], modal: list[str] | None = None) -> str:
    parts = [box(0, 0, 1280, 720, BG), box(0, 0, 1280, 40, "#11131d"),
             t(18, 26, "▣ thegn", TEAL, 17, "600"), t(114, 26, "0.1.0-alpha.157", DIM, 15),
             box(250, 9, 58, 23, "#24434a", radius=3), t(263, 26, "work", TEAL, 14),
             t(1030, 26, "19.0G/94G", DIM, 14), t(1145, 26, "7%", PINK, 14), t(1205, 26, "storm", DIM, 14),
             box(0, 40, 270, 636, "#171a27"), box(270, 40, 680, 636, PANEL), box(950, 40, 330, 636, PANEL2),
             t(18, 72, "WORKSPACES", FG, 14, "600"), t(18, 108, "▾  atlas", TEAL), t(38, 136, "▾  feature/review-pane", FG),
             t(58, 164, "▸  shell", DIM), t(58, 192, "▸  test runner", DIM), t(38, 220, "▸  main", DIM),
             t(18, 270, "TERMINALS", FG, 14, "600"), t(18, 306, "▾  local", TEAL), t(38, 334, "▸  zsh", DIM),
             t(18, 634, "Alt-w  worktree", DIM, 14), t(18, 660, "Ctrl-Space  palette", DIM, 14),
             t(292, 70, "atlas", TEAL, 14, "600"), t(380, 70, "feature/review-pane", FG, 14), t(650, 70, "git", DIM, 14),
             t(716, 70, "work", DIM, 14), t(792, 70, "system", DIM, 14), box(270, 82, 680, 1, "#596075"),
             t(976, 72, right_title, FG, 14, "600"), box(950, 82, 330, 1, "#596075"),
             t(292, 112, title, TEAL, 21, "600"), box(292, 128, 632, 1, "#34394c")]
    for i, line in enumerate(center):
        color = TEAL if line.startswith("✓") else PINK if line.startswith("!") else DIM if line.startswith("·") else FG
        parts.append(t(310, 164 + i * 29, line, color, 17))
    for i, line in enumerate(right):
        color = TEAL if line.startswith("✓") else AMBER if line.startswith("~") else DIM if line.startswith("·") else FG
        parts.append(t(976, 116 + i * 30, line, color, 16))
    parts += [box(0, 676, 1280, 44, "#11131d"), box(10, 688, 64, 22, "#6bded0", radius=2),
              t(19, 704, "NORMAL", "#10141c", 13, "600"), t(96, 704, "Ctrl-Space menu", DIM, 14),
              t(1040, 704, "0 LOC", DIM, 14), t(1120, 704, "7% free", PINK, 14)]
    if modal:
        parts += [box(400, 136, 520, 382, "#202537", "#71809a", 7), box(420, 160, 480, 42, "#10131c", radius=3),
                  t(442, 188, "⌕  " + modal[0], FG, 18)]
        for i, line in enumerate(modal[1:]):
            fill = "#2f4650" if i == 0 else "none"
            parts += [box(420, 220 + i * 43, 480, 37, fill, radius=3), t(442, 245 + i * 43, line, TEAL if i == 0 else FG, 16)]
    return "".join(parts)


def svg(body: str, width: int, height: int) -> str:
    return f'''<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}">
<rect width="{width}" height="{height}" fill="{BG}"/><g font-family="DejaVu Sans Mono, monospace" letter-spacing="0.2">{body}</g></svg>'''


SHOTS = [
    ("01-overview", "Workspace overview", ["$ git status", "On branch feature/review-pane", "✓ working tree clean", "", "$ thegn --open atlas"], "WORKTREE", ["1 changes", "working tree clean", "2 commits", "3 branches"]),
    ("02-worktrees", "Parallel worktrees", ["$ git worktree list", "main             /repo/atlas", "feature/review   /repo/atlas-review", "docs-refresh     /repo/atlas-docs", "✓ 3 worktrees ready"], "PROJECT", ["atlas", "feature/review-pane", "docs-refresh", "main"]),
    ("03-palette", "Command palette", ["Ctrl-Space opens every action", "", "Type to filter; Enter runs the action", "The current worktree stays focused"], "ACTIONS", ["worktree: new", "pane: split", "panel: focus", "git: open diff"], ["worktree", "new worktree", "new project", "open command palette", "focus diff panel"]),
    ("04-review", "Review the diff", [" M src/renderer.rs", " + 18  - 4", "", "@@ render_sidebar()", "+ draw_worktree_tree();", "+ draw_statusbar();", "✓ review ready"], "DIFF / PR", ["Files changed  2", "insertions     18", "deletions        4", "CI             passing"]),
    ("05-merge-queue", "Local merge queue", ["Queue  feature/review-pane", "✓ format", "✓ clippy", "~ integration tests", "", "Gate command is visible and local"], "MERGE QUEUE", ["1  feature/review-pane", "   checks  2/3", "   status  waiting", "", "merge when green"]),
    ("06-agent-pane", "Agent-ready panes", ["$ cargo test -p thegn-core", "running 24 tests", "test config::loads_defaults ... ok", "test worktree::sorts_rows ... ok", "", "✓ 24 passed"], "TERMINALS", ["shell", "test runner", "agent", "Alt-p split pane"]),
    ("07-sandbox", "Sandboxed by default", ["pane admission", "profile     standard", "network     available", "credentials  hidden", "writes      worktree + state", "✓ launch admitted"], "SECURITY", ["standard", "sealed", "doctor", "policy details"]),
    ("08-search", "Search across panes", ["Ctrl-/  search panes", "", "renderer", "  sidebar row", "  statusbar badge", "  panel focus", "✓ 3 matches"], "SEARCH", ["all panes", "current worktree", "history", "next match  Enter"]),
    ("09-drawer", "Files drawer and pins", ["Alt-y  files drawer", "src/", "  renderer.rs", "  worktree.rs", "docs/", "  getting-started.md"], "DRAWERS", ["files", "pins", "lazygit", "editor"]),
    ("10-media", "Native chrome, one session", ["status bar  ▷  now playing", "panel       system / media", "transport   play  next  volume", "", "No external multiplexer required", "✓ session stays together"], "SYSTEM", ["media", "notifications", "calendar", "help"]),
]


def render(body: str, width: int, height: int, name: str, chrome: str) -> None:
    with tempfile.TemporaryDirectory(prefix="thegn-media-") as tmp:
        source = Path(tmp) / f"{name}.svg"
        source.write_text(svg(body, width, height), encoding="utf-8")
        profile = Path(tmp) / "profile"
        target = OUT / f"{name}.png"
        subprocess.run([chrome, "--headless", "--no-sandbox", "--disable-gpu", "--hide-scrollbars",
                        f"--user-data-dir={profile}", "--run-all-compositor-stages-before-draw",
                        f"--window-size={width},{height}", f"--screenshot={target}", source.as_uri()], check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def find_chrome() -> str:
    candidates = (
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
    )
    for candidate in candidates:
        path = shutil.which(candidate)
        if path:
            return path
    if sys.platform == "darwin":
        for app in ("Chromium", "Google Chrome"):
            path = f"/Applications/{app}.app/Contents/MacOS/{app}"
            if Path(path).is_file():
                return path
    raise SystemExit(
        "demo media generation requires Chromium or Google Chrome "
        "on PATH (or Chromium/Google Chrome in /Applications on macOS)"
    )


def social_body() -> str:
    return (box(0, 0, 1280, 640, "#10131c") + box(0, 0, 760, 640, BG) +
            t(88, 168, "thegn", TEAL, 74, "600") + t(92, 222, "A terminal-native Git worktree IDE", FG, 25) +
            t(92, 260, "that is its own multiplexer.", FG, 25) + t(92, 326, "one session  ·  worktrees  ·  panes  ·  review", DIM, 17) +
            box(800, 82, 392, 476, PANEL, "#3c455d", 8) + box(800, 82, 392, 34, "#11131d", radius=8) +
            t(820, 105, "▣ thegn  0.1.0-alpha.157", TEAL, 13) + t(820, 154, "WORKSPACES", FG, 11, "600") +
            t(820, 188, "▾  atlas", TEAL, 15) + t(840, 218, "▾  feature/review-pane", FG, 14) +
            t(840, 248, "▸  shell", DIM, 14) + t(840, 278, "▸  test runner", DIM, 14) +
            box(800, 314, 392, 1, "#3c455d") + t(820, 350, "git   work   system", DIM, 14) +
            t(820, 396, "✓ working tree clean", TEAL, 16) + t(820, 430, "Ctrl-Space  command palette", DIM, 13) +
            box(820, 476, 112, 25, "#6bded0", radius=2) + t(841, 494, "NORMAL", "#10141c", 12, "600"))


def main() -> None:
    chrome = find_chrome()
    OUT.mkdir(parents=True, exist_ok=True)
    for name, title, center, right_title, right, *extra in SHOTS:
        render(terminal(title, center, right_title, right, extra[0] if extra else None), 1280, 720, name, chrome)
    render(social_body(), 1280, 640, "social-preview", chrome)


if __name__ == "__main__":
    main()
