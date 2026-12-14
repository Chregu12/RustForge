#!/usr/bin/env python3
"""Check local inline links in RustForge Markdown files."""
from functools import lru_cache
from pathlib import Path
import os
import re
from urllib.parse import unquote, urlsplit

ROOT = Path(__file__).resolve().parents[1]
LINK = re.compile(r'\]\(([^()\s]+)(?:\s+"[^"]*")?\)')
HEADING = re.compile(r"^#{1,6}\s+(.+?)\s*$")


def prose(path):
    fence = None
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        match = re.match(r"^\s*(`{3,}|~{3,})", line)
        if fence:
            if match and match[1].startswith(fence):
                fence = None
        elif match:
            fence = match[1]
        else:
            yield number, line


@lru_cache(maxsize=None)
def sections(path):
    anchors = set()
    for _, line in prose(path):
        match = HEADING.match(line)
        if not match:
            continue
        title = re.sub(r"\[([^]]+)\]\([^)]+\)", r"\1", match[1])
        slug = re.sub(r"[^\w -]", "", title.lower()).replace(" ", "-")
        key = slug
        duplicate = 0
        while key in anchors:
            duplicate += 1
            key = f"{slug}-{duplicate}"
        anchors.add(key)
    return anchors


@lru_cache(maxsize=None)
def entries(directory):
    return set(os.listdir(directory))


def exists_in_checkout(path):
    # macOS often accepts paths whose spelling would break on Linux.
    if not path.resolve().is_relative_to(ROOT) or not path.exists():
        return False
    while path != ROOT:
        if path.name not in entries(path.parent):
            return False
        path = path.parent
    return True


def check(files):
    errors = []
    links = anchors = 0
    for page in files:
        for number, line in prose(page):
            for raw in LINK.findall(line):
                link = urlsplit(raw)
                if link.scheme or link.netloc:
                    continue
                links += 1
                dest = Path(os.path.normpath(page.parent / unquote(link.path))) if link.path else page
                if not dest.is_relative_to(ROOT) or not exists_in_checkout(dest):
                    reason = "missing local target"
                elif link.fragment and dest.suffix == ".md":
                    anchors += 1
                    if unquote(link.fragment) in sections(dest):
                        continue
                    reason = "missing heading"
                else:
                    continue
                errors.append(f"{page.relative_to(ROOT)}:{number} {reason} {raw}")
    if errors:
        raise SystemExit("\n".join(errors))
    print(f"Checked {links} local links and {anchors} headings in {len(files)} pages.")


def documentation():
    yield from ROOT.glob("*.md")
    # Keep nested checkouts (including the Laravel docs in CI) and build
    # artifacts out of the handbook check. Also works in a source archive.
    for area in (".github", "crates", "docs", "examples", "extensions", "tests"):
        for folder, subdirs, files in os.walk(ROOT / area):
            subdirs[:] = [d for d in subdirs if d not in {"target", "node_modules", ".git", "vendor"}]
            for name in files:
                if name.endswith(".md"):
                    yield Path(folder) / name


if __name__ == "__main__":
    check(sorted(documentation()))
