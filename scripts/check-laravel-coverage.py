"""Compare the official Laravel docs navigation with RF's chapter review.

Usage: python3 scripts/check-laravel-coverage.py /path/to/laravel-docs
The source checkout is read locally. No network, package or Git access is needed.
"""

import argparse
from collections import Counter
from pathlib import Path
import re

REPORT = Path(__file__).resolve().parents[1] / "docs/LARAVEL_PARITY.md"
CHAPTER = re.compile(r"/docs/\{\{version\}\}/([a-z0-9-]+)")
ENTRY = re.compile(r"^\| \[.*?\]\(https://laravel.com/php/docs/13\.x/([a-z0-9-]+)\) \| (\w+) \|", re.M)
PHP = re.compile(r"^[ \t]*```php\b[^\n]*\n(.*?)^[ \t]*```[ \t]*$", re.M | re.S)
CALL = re.compile(r"\b([A-Z][A-Za-z0-9_]*::[a-zA-Z_]\w*)\s*\(")


def scan(root):
    links = CHAPTER.findall((root / "documentation.md").read_text(encoding="utf-8"))
    if not links:
        raise SystemExit("No Laravel chapters found. Check documentation.md and the navigation format.")
    chapters = list(dict.fromkeys(links))
    samples_by_page = {}
    blocks = 0
    mentions = Counter()
    pages = Counter()
    for slug in chapters:
        source = (root / f"{slug}.md").read_text(encoding="utf-8")
        samples = PHP.findall(source)
        blocks += len(samples)
        samples_by_page[slug] = "\n".join(samples)
        observed = CALL.findall(samples_by_page[slug])
        mentions.update(observed)
        pages.update(set(observed))
    print(f"{len(links)} navigation entries, {len(chapters)} pages, {blocks} PHP blocks")
    for name, count in sorted(mentions.items(), key=lambda pair: (-pair[1], pair[0]))[:15]:
        unit = "page" if pages[name] == 1 else "pages"
        print(f"{name:24} {count:4} occurrences on {pages[name]:3} {unit}")
    return samples_by_page, blocks


def check(chapters, blocks, report):
    text = report.read_text(encoding="utf-8")
    audit = report.with_name("LARAVEL_SYNTAX_AUDIT.md").read_text(encoding="utf-8")
    frequencies = re.findall(r"^\| `([^`]+)` \| (\d+) \| (\d+) \|$", audit, re.M)
    if not frequencies:
        raise SystemExit("No frequency table in the syntax audit")
    outdated = set()
    for call, expected_calls, expected_pages in frequencies:
        occurrences = [page.count(call) for page in chapters.values()]
        actual = (sum(occurrences), sum(n > 0 for n in occurrences))
        if actual != (int(expected_calls), int(expected_pages)):
            outdated.add(f"{call} now has {actual[0]} occurrences on {actual[1]} pages")
    entries = ENTRY.findall(text)
    counts = Counter(key for key, _ in entries)
    examples = re.findall(
        r"^\| \[[^\]]+\]\(https://laravel.com/php/docs/13\.x/([a-z0-9-]+)(?:#[^)]*)?\)",
        audit, re.M,
    )
    labels = {"Tested", "Core", "Extension", "Native", "Gap"}
    totals = Counter(r for _, r in entries)
    problems = {
        "Stale syntax counts": outdated,
        "Stale PHP block counts": {
            title for title, content in [("Matrix", text), ("Syntax", audit)]
            if f"{blocks:,} fenced `php` blocks" not in content
                and f"{blocks:,} fenced PHP blocks" not in content
        },
        "Stale label counts": {
            label for label in labels if f"| {label} | {totals[label]} |" not in text
        },
        "Missing chapters": set(chapters) - counts.keys(),
        "Unknown syntax chapters": set(examples) - set(chapters),
        "Stale syntax example count": (
            set() if examples and f"compares {len(examples)} examples" in audit
            else {f"counted {len(examples)} examples"}
        ),
        "Unknown chapters": counts.keys() - set(chapters),
        "Duplicate rows": {key for key, n in counts.items() if n > 1},
        "Unknown ratings": set(totals) - labels,
        "Missing RF sources": {
            link for link in re.findall(r"\]\(([^()\s#]+)(?:#[^)]*)?\)", text + "\n" + audit)
            if ":" not in link and not (report.parent / link).exists()
        },
    }
    for problem, items in problems.items():
        if items:
            print(problem, sorted(items))
    if any(problems.values()):
        raise SystemExit(1)
    print("Chapter ratings", dict(totals))
    print(f"Counted {len(examples)} syntax examples across {len(set(examples))} chapters")
    print(f"Verified {len(frequencies)} syntax counts and both reports' local file links")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="path to a checkout of laravel/docs 13.x")
    parser.add_argument("--scan-only", action="store_true", help="show counts without checking the report")
    args = parser.parse_args()
    chapters, blocks = scan(args.source)
    if not args.scan_only:
        check(chapters, blocks, REPORT)
