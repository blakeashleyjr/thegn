#!/usr/bin/env python3
"""Static checks for the pinned Android SDK in the mobile Nix shell."""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def block_after(source: str, marker: str) -> str | None:
    """Return the brace-delimited expression immediately following marker."""
    start = source.find(marker)
    if start < 0:
        return None
    opening = source.find("{", start + len(marker))
    if opening < 0:
        return None
    depth = 0
    for index in range(opening, len(source)):
        if source[index] == "{":
            depth += 1
        elif source[index] == "}":
            depth -= 1
            if depth == 0:
                return source[opening + 1 : index]
    return None


def mobile_block(flake: str) -> str | None:
    start = flake.find("devShells.mobile =")
    end = flake.find("devShells.default =", start)
    return None if start < 0 or end < 0 else flake[start:end]


def test_mobile_shell_uses_androidenv(flake: str, _readme: str, _gradle: str) -> list[str]:
    problems: list[str] = []
    shell = mobile_block(flake)
    if shell is None:
        return ["flake.nix devShells.mobile is missing"]
    if "androidenv.composeAndroidPackages" not in flake:
        problems.append("flake.nix does not compose Android packages with androidenv")
    if not re.search(r"\bincludeNDK\s*=\s*true\s*;", flake):
        problems.append("androidenv composition must set includeNDK = true")
    if not re.search(r"\bndkVersions\s*=\s*\[\s*androidNdkVersion\s*\]\s*;", flake):
        problems.append("androidenv composition must use androidNdkVersion")
    if "androidSdk" not in shell:
        problems.append("devShells.mobile does not include the androidenv SDK")
    return problems


def test_ndk_is_r28_or_newer(flake: str, _readme: str, _gradle: str) -> list[str]:
    match = re.search(r'\bandroidNdkVersion\s*=\s*"([^"]+)"\s*;', flake)
    if match is None:
        return ["flake.nix androidNdkVersion binding is missing"]
    version = match.group(1)
    major = re.match(r"(\d+)\.", version)
    if major is None or int(major.group(1)) < 28:
        return [f"NDK {version} is older than r28"]
    return []


def test_licence_scoped(flake: str, _readme: str, _gradle: str) -> list[str]:
    problems: list[str] = []
    android_import = block_after(flake, "androidPkgs = import nixpkgs")
    license_setting = "config.android_sdk.accept_license = true;"
    if (
        flake.count(license_setting) != 1
        or android_import is None
        or license_setting not in android_import
    ):
        problems.append("Android licence acceptance must appear once inside androidPkgs")
    if re.search(r"\ballowUnfree\s*=\s*true\b", flake):
        problems.append("flake.nix must not enable allowUnfree globally")
    if not re.search(
        r"config\.allowUnfreePredicate\s*=\s*pkg:\s*"
        r"builtins\.elem\s*\(pkgs\.lib\.getName\s+pkg\)\s+androidUnfreeNames\s*;",
        android_import or "",
    ):
        problems.append("androidPkgs must use an explicit androidUnfreeNames predicate")
    names = re.search(r"\bandroidUnfreeNames\s*=\s*\[(.*?)\]", flake, re.DOTALL)
    expected_names = {
        "androidsdk",
        "android-sdk-platform-tools",
        "android-sdk-tools",
        "android-sdk-build-tools",
        "android-sdk-platforms",
        "android-sdk-ndk",
        "cmdline-tools",
        "platform-tools",
        "build-tools",
        "platforms",
        "ndk",
        "tools",
        "cmake",
    }
    actual_names = set(re.findall(r'"([^"]+)"', names.group(1))) if names else set()
    if names is None or actual_names != expected_names:
        problems.append(
            "androidUnfreeNames must exactly match the Android SDK and archive derivations"
        )
    return problems


def test_default_shell_has_no_android(flake: str, _readme: str, _gradle: str) -> list[str]:
    problems: list[str] = []
    for shell_name in ("default", "ci"):
        shell = block_after(flake, f"devShells.{shell_name} = pkgs.mkShell")
        if shell is None:
            problems.append(f"flake.nix devShells.{shell_name} block is missing")
        elif re.search(r"android", shell, re.IGNORECASE):
            problems.append(f"devShells.{shell_name} must not include Android packages")
    return problems


def test_mobile_shell_exports_paths(flake: str, _readme: str, _gradle: str) -> list[str]:
    shell = mobile_block(flake)
    if shell is None:
        return ["flake.nix devShells.mobile is missing"]
    problems: list[str] = []
    variables = ("ANDROID_HOME", "ANDROID_SDK_ROOT", "ANDROID_NDK_ROOT", "ANDROID_NDK_HOME")
    for variable in variables:
        if not re.search(rf"\b{variable}\s*=", shell):
            problems.append(f"devShells.mobile does not set {variable}")
    if not re.search(
        r'ANDROID_NDK_ROOT\s*=\s*"\$\{androidSdkRoot\}/ndk/\$\{androidNdkVersion\}"',
        shell,
    ):
        problems.append("ANDROID_NDK_ROOT must use androidNdkVersion under the SDK root")
    if flake.count('"28.2.13676358"') != 1:
        problems.append("NDK version must have one source literal in flake.nix")
    return problems


def test_readme_versions_match_flake(flake: str, readme: str, _gradle: str) -> list[str]:
    bindings = {
        "androidPlatformVersion": "36",
        "androidBuildToolsVersion": "36.0.0",
        "androidNdkVersion": "28.2.13676358",
    }
    problems: list[str] = []
    for name, expected in bindings.items():
        match = re.search(rf'\b{name}\s*=\s*"([^"]+)"\s*;', flake)
        if match is None or match.group(1) != expected:
            problems.append(f"flake.nix {name} must be {expected}")
        if expected not in readme:
            problems.append(f"mobile/README.md is missing version {expected}")
    if "android-36" not in readme:
        problems.append("mobile/README.md must name platform android-36")
    return problems


def test_gradle_sdk_matches_flake(flake: str, _readme: str, gradle: str) -> list[str]:
    bindings = (
        ("compileSdk", "androidPlatformVersion", r"compileSdk\s*=\s*(\d+)"),
        ("targetSdk", "androidPlatformVersion", r"targetSdk\s*=\s*(\d+)"),
        (
            "buildToolsVersion",
            "androidBuildToolsVersion",
            r'buildToolsVersion\s*=\s*"([^"]+)"',
        ),
        ("ndkVersion", "androidNdkVersion", r'ndkVersion\s*=\s*"([^"]+)"'),
    )
    problems: list[str] = []
    for key, binding, gradle_pattern in bindings:
        expected = re.search(rf'\b{binding}\s*=\s*"([^"]+)"\s*;', flake)
        actual = re.search(rf"\b{gradle_pattern}", gradle)
        if actual is None:
            problems.append(f"gradle {key} is missing")
        elif expected is None:
            problems.append(f"flake.nix {binding} is missing")
        elif actual.group(1) != expected.group(1):
            problems.append(
                f"gradle {key} {actual.group(1)} does not match {binding} {expected.group(1)}"
            )
    return problems


def test_mobile_shell_has_gradle(flake: str, _readme: str, _gradle: str) -> list[str]:
    shell = mobile_block(flake)
    if shell is None or not re.search(r"\bpkgs\.gradle(_\d+)?\b", shell):
        return ["devShells.mobile does not provide gradle"]
    return []


CHECKS = (
    test_mobile_shell_uses_androidenv,
    test_ndk_is_r28_or_newer,
    test_licence_scoped,
    test_default_shell_has_no_android,
    test_mobile_shell_exports_paths,
    test_readme_versions_match_flake,
    test_gradle_sdk_matches_flake,
    test_mobile_shell_has_gradle,
)


def problems_for(flake: str, readme: str, gradle: str) -> list[str]:
    return [problem for check in CHECKS for problem in check(flake, readme, gradle)]


def selftest() -> list[str]:
    flake = (ROOT / "flake.nix").read_text(encoding="utf-8")
    readme = (ROOT / "mobile/README.md").read_text(encoding="utf-8")
    gradle = (ROOT / "gui/platform/android/app/build.gradle.kts").read_text(encoding="utf-8")
    problems: list[str] = []
    old_ndk = flake.replace(
        'androidNdkVersion = "28.2.13676358";',
        'androidNdkVersion = "27.2.12479018";',
    )
    if not any("older than r28" in item for item in problems_for(old_ndk, readme, gradle)):
        problems.append("selftest: an r27 NDK mutation was not rejected")
    broad_unfree = flake.replace(
        "config.android_sdk.accept_license = true;",
        "allowUnfree = true;\n        config.android_sdk.accept_license = true;",
    )
    if not any(
        "allowUnfree globally" in item for item in problems_for(broad_unfree, readme, gradle)
    ):
        problems.append("selftest: global allowUnfree was not rejected")
    broadened_android = flake.replace(
        '"cmake"\n      ];',
        '"cmake"\n        "steam"\n      ];',
    )
    if not any("exactly match" in item for item in problems_for(broadened_android, readme, gradle)):
        problems.append("selftest: an unrelated unfree name was not rejected")
    drifting_ndk = flake.replace(
        "ndkVersions = [androidNdkVersion];",
        'ndkVersions = ["27.2.12479018"];',
    )
    if not any(
        "must use androidNdkVersion" in item for item in problems_for(drifting_ndk, readme, gradle)
    ):
        problems.append("selftest: an NDK composition version drift was not rejected")
    drifting_compile_sdk = gradle.replace("compileSdk = 36", "compileSdk = 35")
    if not any(
        "does not match androidPlatformVersion" in item
        for item in problems_for(flake, readme, drifting_compile_sdk)
    ):
        problems.append("selftest: a compileSdk mismatch was not rejected")
    missing_build_tools = gradle.replace('    buildToolsVersion = "36.0.0"\n', "")
    if not any(
        "buildToolsVersion is missing" in item
        for item in problems_for(flake, readme, missing_build_tools)
    ):
        problems.append("selftest: a missing buildToolsVersion was not rejected")
    missing_gradle = flake.replace("pkgs.gradle_8", "pkgs.gradle_removed")
    if not any(
        "does not provide gradle" in item
        for item in problems_for(missing_gradle, readme, gradle)
    ):
        problems.append("selftest: a missing Gradle package was not rejected")
    return problems


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--selftest",
        action="store_true",
        help="check that representative mutations fail",
    )
    args = parser.parse_args()
    if args.selftest:
        problems = selftest()
    else:
        flake = (ROOT / "flake.nix").read_text(encoding="utf-8")
        readme = (ROOT / "mobile/README.md").read_text(encoding="utf-8")
        gradle = (ROOT / "gui/platform/android/app/build.gradle.kts").read_text(
            encoding="utf-8"
        )
        problems = problems_for(flake, readme, gradle)
    for problem in problems:
        print(f"ERROR: {problem}", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    raise SystemExit(main())
