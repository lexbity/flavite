#!/usr/bin/env python3
"""Convert Markdown documentation into Hugo-compatible content.

Stage 1 of the website pipeline. The flavite website (Hugo + Symblix theme)
is maintained in a separate repository; this script exports this repo's
``docs/*.md`` into a ``flavite-content`` tree whose layout the website's
``scripts/import-content.sh`` consumes (stage 2, flattening into
``content/en/docs/latest/<slug>.md``)::

    docs/SETUP.md          -> getting-started/SETUP.md
    docs/APP-GUIDE.md      -> guides/APP-GUIDE.md
    docs/CLI-GUIDE.md      -> guides/CLI-GUIDE.md
    docs/APP-FEATURES.md   -> guides/APP-FEATURES.md
    docs/QueryLanguage.md  -> miscellaneous/QueryLanguage.md

The mapping is explicit (``PAGES`` below), not keyword-derived: a keyword
heuristic silently misfiled ``APP-FEATURES.md``, which is how the advanced
editing reference never reached the site. ``RELEASING.md`` is a maintainer
document and is intentionally not exported. Unknown ``.md`` files fall back
to ``miscellaneous/`` with a warning so new docs are never silently dropped;
add them to ``PAGES`` (and to the site importer's ``MAP``) when they appear.
"""

from __future__ import annotations

import argparse
import re
import shutil
import sys
from datetime import datetime, timezone
from pathlib import Path

# Explicit page map: source filename -> (flavite-content folder, weight).
# Folder names must match the website importer's source paths.
PAGES: dict[str, tuple[str, int]] = {
    "SETUP.md": ("getting-started", 10),
    "APP-GUIDE.md": ("guides", 15),
    "APP-FEATURES.md": ("guides", 17),
    "CLI-GUIDE.md": ("guides", 20),
    "QueryLanguage.md": ("miscellaneous", 25),
}

# Maintainer-internal documents that must not be published on the website.
EXCLUDE = {"RELEASING.md"}

FRONT_MATTER_DELIM = re.compile(r"\A---\s*\n.*?\n---\s*\n", re.DOTALL)
HEADING_RE = re.compile(r"\A#{1,6}\s+(.+?)\s*#*\s*$")


def categorize(filename: str) -> tuple[str, int]:
    """Return (folder, weight) for a source filename.

    Known pages use the explicit ``PAGES`` map; unknown files fall back to
    ``miscellaneous/`` (with a warning in ``main``) so they are exported
    rather than silently dropped.
    """
    if filename in PAGES:
        return PAGES[filename]
    return "miscellaneous", 30


def extract_title(content: str, filename: str) -> tuple[str, str]:
    """Extract a title from the content (first heading), falling back to the
    filename. Returns (title, content_with_heading_stripped)."""
    for line in content.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        match = HEADING_RE.match(stripped)
        if match:
            return match.group(1), content
        break  # non-empty, non-heading first line: keep content untouched
    # No leading heading — derive from the filename.
    stem = Path(filename).stem
    title = stem.replace("-", " ").replace("_", " ").title()
    return title, content


def strip_front_matter(content: str) -> str:
    """Remove an existing YAML front matter block, if present."""
    return FRONT_MATTER_DELIM.sub("", content)


def lastmod(path: Path) -> str:
    """File modification time as a Hugo-friendly UTC timestamp."""
    mtime = datetime.fromtimestamp(path.stat().st_mtime, tz=timezone.utc)
    return mtime.strftime("%Y-%m-%dT%H:%M:%S+00:00")


def convert_file(src: Path, out_root: Path, project_name: str) -> Path:
    content = src.read_text(encoding="utf-8")
    content = strip_front_matter(content)

    title, content = extract_title(content, src.name)
    folder, weight = categorize(src.name)

    front_matter = (
        "---\n"
        f'title: "{project_name} - {title}"\n'
        f"weight: {weight}\n"
        "type: docs\n"
        "draft: false\n"
        f"lastmod: {lastmod(src)}\n"
        "---\n\n"
    )

    dest = out_root / folder / src.name
    dest.parent.mkdir(parents=True, exist_ok=True)
    dest.write_text(front_matter + content, encoding="utf-8")
    return dest


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--source",
        type=Path,
        default=Path("docs"),
        help="directory containing source .md files (default: ./docs)",
    )
    parser.add_argument(
        "--output",
        type=Path,
        default=Path("flavite-content/docs"),
        help="flavite-content output directory (default: ./flavite-content/docs)",
    )
    parser.add_argument(
        "--project-name",
        default="flavite",
        help="project name used in titles (default: flavite)",
    )
    args = parser.parse_args(argv)

    source = args.source.resolve()
    if not source.is_dir():
        parser.error(f"source directory not found: {source}")

    project_name = args.project_name

    md_files = sorted(source.glob("*.md"))
    if not md_files:
        print(f"No .md files found in {source}", file=sys.stderr)
        return 1

    exported = 0
    for src in md_files:
        if src.name in EXCLUDE:
            print(f"skipped (maintainer-internal)  {src.name}")
            continue
        if src.name not in PAGES:
            print(f"warning: {src.name} not in PAGES map; exporting to "
                  f"miscellaneous/ — add it to PAGES and to the site "
                  f"importer's MAP", file=sys.stderr)
        dest = convert_file(src, args.output, project_name)
        exported += 1
        print(f"{src} -> {dest}")

    print(f"\nConverted {exported} file(s) into {args.output}/")

    # Screenshots referenced as /screenshots/<name>.png from the docs are
    # copied to <output>/../static/screenshots/ (the flavite-content static
    # tree); the website importer copies them into the site's static/.
    shots = source / "screenshots"
    if shots.is_dir():
        dest = args.output.parent / "static" / "screenshots"
        dest.mkdir(parents=True, exist_ok=True)
        for img in sorted(shots.iterdir()):
            if img.is_file():
                shutil.copy2(img, dest / img.name)
                print(f"{img} -> {dest / img.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
