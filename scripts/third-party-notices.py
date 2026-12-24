#!/usr/bin/env python3
"""Writes the licence notices that ship inside the app (packaging/README.md).

Usage: scripts/third-party-notices.py [OUT_DIR] [FFMPEG_DIST_DIR]

OUT_DIR (default target/notices) receives:
  LICENSE.md               StreamGG's own licence
  THIRD-PARTY-NOTICES.txt  every crate linked into `streamgg` for this machine's target, from
                           `cargo metadata`, with the licence files each crate ships (identical
                           texts once), then FFmpeg's notice
  OFL.txt                  the licence of the bundled fonts (crates/streamgg-app/assets/fonts)
  FFmpeg/                  FFmpeg's own licence files, from FFMPEG_DIST_DIR (default: this
                           system's folder under third_party/ffmpeg/dist)

Standard library only; run it from anywhere in the repository before `cargo packager`.
"""

import json
import os
import platform
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
APP = "streamgg-app"
LICENCE_PREFIXES = ("LICENSE", "LICENCE", "COPYING", "NOTICE", "COPYRIGHT", "UNLICENSE")


def host_triple() -> str:
    out = subprocess.run(["rustc", "-vV"], capture_output=True, encoding="utf-8", check=True).stdout
    return next(line.split(": ", 1)[1] for line in out.splitlines() if line.startswith("host: "))


def linked_packages(metadata: dict) -> list:
    """The packages the app links for this target, as cargo resolves its features: its normal
    dependencies, transitively; not build or dev ones."""
    tree = subprocess.run(
        ["cargo", "tree", "-p", APP, "-e", "normal", "--prefix", "none", "--no-dedupe", "-f", "{p}", "--locked"],
        cwd=ROOT,
        capture_output=True,
        encoding="utf-8",
        check=True,
    ).stdout
    linked = {tuple(line.split()[:2]) for line in tree.splitlines() if line.strip()}
    workspace = set(metadata["workspace_members"])
    return sorted(
        (
            package
            for package in metadata["packages"]
            if package["id"] not in workspace and (package["name"], "v" + package["version"]) in linked
        ),
        key=lambda package: (package["name"], package["version"]),
    )


def licence_files(package: dict) -> list:
    folder = Path(package["manifest_path"]).parent
    files = []
    for path in sorted(folder.iterdir()):
        if path.is_file() and path.name.upper().startswith(LICENCE_PREFIXES):
            files.append(path)
    if package.get("license_file"):
        named = folder / package["license_file"]
        if named.is_file() and named not in files:
            files.append(named)
    return files


def ffmpeg_dist() -> Path:
    system = platform.system()
    name = "windows-x64" if system == "Windows" else f"macos-{'arm64' if platform.machine() == 'arm64' else 'x86_64'}"
    return ROOT / "third_party" / "ffmpeg" / "dist" / name


def main() -> int:
    out = Path(sys.argv[1]) if len(sys.argv) > 1 else ROOT / "target" / "notices"
    ffmpeg = Path(sys.argv[2]) if len(sys.argv) > 2 else ffmpeg_dist()
    metadata = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", host_triple()],
            cwd=ROOT,
            capture_output=True,
            encoding="utf-8",
            check=True,
        ).stdout
    )
    packages = linked_packages(metadata)

    # Identical licence texts are printed once, with every crate that ships them.
    texts: dict = {}
    lines = [
        "StreamGG third-party notices",
        "",
        "StreamGG itself is free software under the GNU General Public License, version 3 only: see",
        "LICENSE.md beside this file. Its source code is at https://github.com/TipGG-co/streamgg.",
        "",
        "StreamGG includes the following open-source software. Each crate is listed with its",
        "version, its licence (SPDX expression) and its source; the licence texts follow.",
        "FFmpeg's notice and the fonts' licence come last.",
        "",
        "== Crates ==",
        "",
    ]
    missing = []
    for package in packages:
        label = f"{package['name']} {package['version']}"
        source = package.get("repository") or package.get("homepage") or "crates.io"
        lines.append(f"{label} | {package.get('license') or 'see licence file'} | {source}")
        files = licence_files(package)
        if not files:
            missing.append(label)
        for path in files:
            text = path.read_text(encoding="utf-8", errors="replace").strip()
            texts.setdefault(text, []).append(label)
    lines += ["", "== Licence texts ==", ""]
    for text, users in texts.items():
        lines += ["-" * 78, "Used by: " + ", ".join(users), "", text, ""]
    if missing:
        lines += [
            "-" * 78,
            "These crates ship no licence file; the standard text of the licence named above applies:",
            ", ".join(missing),
            "",
        ]

    out.mkdir(parents=True, exist_ok=True)
    (out / "FFmpeg").mkdir(exist_ok=True)
    version = (ffmpeg / "VERSION").read_text(encoding="utf-8").split()
    for name in ("COPYING.LGPLv2.1", "LICENSE.md", "LICENSE.txt"):
        if (ffmpeg / name).is_file():
            shutil.copyfile(ffmpeg / name, out / "FFmpeg" / name)
    if not any((out / "FFmpeg").iterdir()):
        sys.exit(f"no FFmpeg licence file in {ffmpeg}")
    # The macOS build changes FFmpeg's source (LGPL 2.1 section 2): the changes ship with it.
    patched = "patches" in version
    if patched:
        for fix in sorted((ROOT / "scripts" / "ffmpeg-patches").glob("*.patch")):
            shutil.copyfile(fix, out / "FFmpeg" / fix.name)
    lines += [
        "== FFmpeg ==",
        "",
        "This software uses libraries from the FFmpeg project (https://ffmpeg.org) under the",
        "GNU Lesser General Public License version 2.1 or later. The libraries are separate,",
        "dynamically linked files next to the program (Windows) or in Contents/Frameworks (macOS);",
        "they may be replaced with your own build of the same version. FFmpeg is built without",
        "--enable-gpl and without --enable-nonfree.",
        f"Version: FFmpeg {version[1] if len(version) > 1 else 'unknown'}.",
        f"Source: https://ffmpeg.org/releases/ffmpeg-{version[1] if len(version) > 1 else ''}.tar.xz",
        "How it is built: scripts/fetch-ffmpeg.sh in StreamGG's repository. The licence texts are",
        "in the FFmpeg folder beside this file.",
        *(
            [
                "This build changes FFmpeg's source with the .patch files in the FFmpeg folder beside",
                "this file; each one says what it changes and why.",
            ]
            if patched
            else []
        ),
        "",
        "== Fonts ==",
        "",
        "Plus Jakarta Sans, JetBrains Mono and Unbounded are under the SIL Open Font License 1.1;",
        "see OFL.txt beside this file.",
        "",
    ]
    (out / "THIRD-PARTY-NOTICES.txt").write_text("\n".join(lines), encoding="utf-8")
    shutil.copyfile(ROOT / "crates" / APP / "assets" / "fonts" / "OFL.txt", out / "OFL.txt")
    shutil.copyfile(ROOT / "LICENSE.md", out / "LICENSE.md")
    print(f"{len(packages)} crates, {len(texts)} distinct licence texts, {len(missing)} without a file -> {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
