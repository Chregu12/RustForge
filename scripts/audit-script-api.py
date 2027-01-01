#!/usr/bin/env python3
"""Inventory explicit Rust public function declarations and script facade inputs."""

import argparse
from bisect import bisect_right
from collections import Counter
import re
from pathlib import Path
import tomllib


ROOT = Path(__file__).resolve().parents[1]
IDENT = r"(?:r#)?[A-Za-z_]\w*"
TOKEN = re.compile(
    r"\s+|//[^\n]*|/\*|(?:br|cr|r)(?P<hashes>\#*)\"|"
    r"(?:b|c)?\"(?:\\.|[^\"\\])*\"|(?:b)?'(?:\\(?:u\{[^}]+\}|x..|.)|[^'\\\n])'|"
    rf"{IDENT}|::|->|.",
    re.DOTALL,
)
COMMENT = re.compile(r"/\*|\*/")
QUALIFIERS = {"async", "const", "default", "extern", "unsafe", "<literal>"}
SKIP_DIRS = {"target", ".git"}


def tokenize(source):
    tokens, offsets = [], []
    offset = 0
    while offset < len(source):
        match = TOKEN.match(source, offset)
        token = match[0]
        offset = match.end()
        if token.startswith("/*"):
            depth = 1
            while depth:
                delimiter = COMMENT.search(source, offset)
                if delimiter is None:
                    raise ValueError("unclosed block comment")
                offset = delimiter.end()
                depth += 1 if delimiter[0] == "/*" else -1
            continue
        if token.isspace() or token.startswith("//"):
            continue
        if match["hashes"] is not None:
            delimiter = '"' + match["hashes"]
            end = source.find(delimiter, offset)
            if end < 0:
                raise ValueError("unclosed raw string")
            offset = end + len(delimiter)
            token = "<literal>"
        elif '"' in token or (token.endswith("'") and len(token) > 1):
            token = "<literal>"
        tokens.append(token)
        offsets.append(match.start())
    return tokens, offsets


def paired_groups(tokens):
    pairs, stack = {}, []
    for index, token in enumerate(tokens):
        if token in ("(", "[", "{"):
            stack.append((token, index))
        elif token in (")", "]", "}"):
            if stack and stack[-1][0] == {")": "(", "]": "[", "}": "{"}[token]:
                _, start = stack.pop()
                pairs[start] = index + 1
    return pairs


def skip_generics(tokens, pairs, start):
    depth = 1
    cursor = start + 1
    while cursor < len(tokens) and depth:
        token = tokens[cursor]
        depth += (token == "<") - (token == ">")
        cursor = pairs.get(cursor, cursor + 1)
    return cursor


def path_name(tokens, start):
    cursor = start + (tokens[start:start + 1] == ["::"])
    if cursor >= len(tokens) or not re.fullmatch(IDENT, tokens[cursor]):
        return None
    while tokens[cursor + 1:cursor + 2] == ["::"] and cursor + 2 < len(tokens):
        cursor += 2
    return tokens[cursor]


def result_aliases(tokens, pairs):
    for index, token in enumerate(tokens):
        if token != "type" or index + 2 >= len(tokens):
            continue
        name = tokens[index + 1]
        if not re.fullmatch(IDENT, name):
            continue
        cursor = index + 2
        if tokens[cursor] == "<":
            cursor = skip_generics(tokens, pairs, cursor)
        if tokens[cursor:cursor + 1] == ["="]:
            yield name, path_name(tokens, cursor + 1)


def script_impls(tokens, pairs):
    for index, token in enumerate(tokens):
        if token != "#" or tokens[index + 1:index + 2] != ["["]:
            continue
        end = pairs.get(index + 1)
        if end is None:
            continue
        cursor = index + 2
        while tokens[cursor + 1:cursor + 2] == ["::"]:
            cursor += 2
        if tokens[cursor:cursor + 1] != ["script_facade"]:
            continue
        while tokens[end:end + 2] == ["#", "["] and end + 1 in pairs:
            end = pairs[end + 1]
        if tokens[end:end + 1] != ["impl"]:
            continue
        cursor = end + 1
        while cursor < len(tokens):
            if tokens[cursor] == "{" and cursor in pairs:
                yield cursor, pairs[cursor]
                break
            if tokens[cursor] == ";":
                break
            if tokens[cursor] == "<":
                cursor = skip_generics(tokens, pairs, cursor)
            else:
                cursor = pairs.get(cursor, cursor + 1)


def declarations(tokens, pairs):
    impls = sorted(script_impls(tokens, pairs))
    starts = [start for start, _ in impls]
    brace_stack = []
    for index, token in enumerate(tokens):
        while brace_stack and brace_stack[-1][1] <= index:
            brace_stack.pop()
        if token == "{" and index in pairs:
            brace_stack.append((index, pairs[index]))
        if token != "pub":
            continue
        cursor = index + 1
        while cursor < len(tokens) and tokens[cursor] in QUALIFIERS:
            cursor += 1
        if tokens[cursor:cursor + 1] != ["fn"] or cursor + 2 >= len(tokens):
            continue
        name = tokens[cursor + 1]
        if not re.fullmatch(IDENT, name):
            continue
        is_async = "async" in tokens[index + 1:cursor]
        cursor += 2
        if tokens[cursor] == "<":
            cursor = skip_generics(tokens, pairs, cursor)
        if tokens[cursor:cursor + 1] != ["("] or cursor not in pairs:
            continue
        after_parameters = pairs[cursor]
        result = None
        if tokens[after_parameters:after_parameters + 1] == ["->"]:
            result = path_name(tokens, after_parameters + 1)
        impl_index = bisect_right(starts, index) - 1
        generated = (
            impl_index >= 0 and bool(brace_stack) and brace_stack[-1] == impls[impl_index]
        )
        yield index, name, is_async, result, generated


def workspace_members():
    workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]
    excluded = {path for pattern in workspace.get("exclude", []) for path in ROOT.glob(pattern)}
    for member in sorted({path for pattern in workspace["members"] for path in ROOT.glob(pattern)}):
        if member not in excluded:
            yield member, tomllib.loads((member / "Cargo.toml").read_text())["package"]["name"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--details", action="store_true", help="List each declaration as TSV")
    args = parser.parse_args()
    counts = {}
    candidates = []
    alias_edges = set()

    for member, package in workspace_members():
        stats = counts[package] = Counter()
        for path in sorted(member.rglob("*.rs")):
            if SKIP_DIRS.intersection(path.relative_to(member).parts):
                continue
            source = path.read_text(encoding="utf-8")
            tokens, offsets = tokenize(source)
            pairs = paired_groups(tokens)
            alias_edges.update(result_aliases(tokens, pairs))
            stats["files"] += 1
            stats["lines"] += source.count("\n") + bool(source and not source.endswith("\n"))
            newlines = [match.start() for match in re.finditer("\n", source)]
            for index, name, is_async, output, generated in declarations(tokens, pairs):
                line = bisect_right(newlines, offsets[index]) + 1
                candidates.append((package, path.relative_to(ROOT), line, name, is_async, output, generated))

    aliases = {"Result"}
    while True:
        expanded = aliases | {name for name, target in alias_edges if target in aliases}
        if expanded == aliases:
            break
        aliases = expanded

    if args.details:
        print("package\tpath\tline\tname\tasync\tresult_type\tscript_facade_input")
    for package, path, line, name, is_async, output, generated in candidates:
        has_result = output in aliases
        stats = counts[package]
        stats.update({
            "public_fn": 1,
            "async": is_async,
            "result": has_result,
            "both": is_async and has_result,
            "script_input": generated,
            "script_async_or_result": generated and (is_async or has_result),
        })
        if args.details:
            print(package, path, line, name, int(is_async), output if has_result else "-",
                  int(generated), sep="\t")

    if not args.details:
        columns = ("files", "lines", "public_fn", "async", "result", "both",
                   "script_input", "script_async_or_result")
        print("package", *columns, sep="\t")
        for package, stats in counts.items():
            print(package, *(stats[key] for key in columns), sep="\t")
        total = sum(counts.values(), Counter())
        print(f"TOTAL ({len(counts)} members)", *(total[key] for key in columns), sep="\t")


if __name__ == "__main__":
    main()
