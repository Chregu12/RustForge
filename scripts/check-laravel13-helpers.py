#!/usr/bin/env python3
"""Verify the Laravel 13 helper index against the public Rust API rendered by rustdoc.

Sources: https://laravel.com/php/docs/13.x/{helpers,strings,collections}
The index checks discoverability. The Rust integration tests check behavior.
"""
import argparse
import json
from pathlib import Path
import re
import subprocess

HERE = Path(__file__).resolve().parent
COUNTS = {"arr": 63, "number": 21, "misc": 76, "str": 98, "chain": 120, "collection": 157}


def rust_name(name):
    name = name.rsplit("::", 1)[-1]
    name = re.sub(r"([a-z0-9])([A-Z])", r"\1_\2", name)
    return re.sub(r"([A-Z]+)([A-Z][a-z])", r"\1_\2", name).lower()


def catalog():
    data = json.loads((HERE / "laravel13-helpers.json").read_text(encoding="utf-8"))
    if set(data) != set(COUNTS):
        raise ValueError("Unexpected helper groups")
    for group, count in COUNTS.items():
        names = data[group]
        if len(names) != count or len(set(names)) != count:
            raise ValueError(f"Expected {count} distinct index entries in {group}")
        if any(not re.fullmatch(r"(?:(?:Number|Arr|Str)::)?[A-Za-z_]\w*", n) for n in names):
            raise ValueError(f"Invalid helper name in {group}")
    return data


def inventory(docs):
    def functions(*modules):
        # Read current module indexes, including re-exports. Cargo may retain
        # old fn.*.html files from prior builds in the target directory.
        names = set()
        for module in modules:
            page = (docs / module / "index.html").read_text(encoding="utf-8")
            names.update(re.findall(r'href="[^"#]*?fn\.([A-Za-z0-9_]+)\.html"', page))
        return names

    def methods(*pages):
        result = set()
        for page in pages:
            html = (docs / page).read_text(encoding="utf-8")
            result.update(re.findall(r'id="method\.([a-z0-9_]+)"', html))
        return result

    def macro(module, name):
        index = (docs / module / "index.html").read_text(encoding="utf-8")
        return f'href="macro.{name}.html"' in index

    arrays = functions("rf_helpers/arr")
    miscellaneous = functions("rf_helpers", "rf_helpers/url", "rf_helpers/misc",
                              "rf_helpers/path", "rf_global_helpers", "rf", "rf/helpers")
    for name in ("dd", "dump"):
        if macro("rf_helpers", name):
            miscellaneous.add(name)
    collections = methods("rf_collections/collection/struct.Collection.html",
                          "rf_collections/struct.KeyedCollection.html",
                          "rf_collections/lazy/struct.LazyCollection.html")
    if macro("rf_collections", "collection_macro"):
        collections.add("macro")
    strings = functions("rf_helpers/str")
    strings |= miscellaneous & {"__", "str", "trans", "trans_choice"}
    return {
        "arr": arrays,
        "number": methods("rf_helpers/number/struct.Number.html"),
        "misc": miscellaneous,
        "str": strings,
        "chain": methods("rf_helpers/str/struct.Stringable.html"),
        "collection": collections,
    }


def verify(docs):
    public = inventory(docs)
    index = catalog()
    missing = []
    for group, names in index.items():
        for name in names:
            # The global last(items) and Arr::last(items, predicate) are
            # different operations with distinct signatures in Rust.
            location = "misc" if group == "arr" and name in ("head", "last") else group
            if rust_name(name) not in public[location]:
                missing.append(f"{group}/{name}")
    if missing:
        raise SystemExit("Missing public operations: " + ", ".join(missing))
    print(f"Verified {sum(COUNTS.values())} Laravel 13 index entries against rustdoc.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--docs", type=Path, help="Path to already generated target/doc")
    args = parser.parse_args()
    docs = args.docs
    if docs is None:
        root = HERE.parent
        info = subprocess.check_output(["cargo", "metadata", "--locked", "--no-deps",
                                        "--format-version=1"], cwd=root)
        docs = Path(json.loads(info)["target_directory"]) / "doc"
        subprocess.run(["cargo", "doc", "--locked", "--no-deps", "--all-features",
                        "-p", "rf", "-p", "rf-global-helpers", "-p", "rf-helpers",
                        "-p", "rf-collections"], check=True, cwd=root)
    verify(docs)


if __name__ == "__main__":
    main()
