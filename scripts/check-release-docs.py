#!/usr/bin/env python3
"""Check the support inventory and relative links used by the release guides."""

from collections import Counter
from pathlib import Path
import re
import sys
import tomllib
from urllib.parse import unquote, urlsplit

ROOT = Path(__file__).resolve().parent.parent
GUIDES = (
    "README.md",
    "docs/BUILD_AN_API.md",
    "SECURITY.md",
    "CHANGELOG.md",
    "docs/PRODUCTION_BACKENDS.md",
    "docs/RELEASE_VERIFICATION.md",
    *(f"docs/LARAVEL_13_{area}.md" for area in (
        "AI", "COMMANDS", "CORE", "DATA", "IDENTITY", "LANG", "LOCAL",
        "MEDIA", "PARITY", "SERVICES", "TESTING", "WEB",
    )),
    "docs/LINUX_STAGING.md",
    "docs/LINUX_VM_STAGING.md",
    "docs/STABLE_CORE.md",
    "docs/TIERS.md",
    "examples/reference-app/README.md",
    "examples/reference-app/k8s/README.md",
    "extensions/rf-ai/README.md",
    "extensions/rf-auth-scaffolding/README.md",
    "extensions/rf-authorization/README.md",
    "extensions/rf-breeze/README.md",
    "extensions/rf-cashier/README.md",
    "extensions/rf-console/README.md",
    "extensions/rf-deploy/README.md",
    "extensions/rf-dusk/README.md",
    "extensions/rf-envoy/README.md",
    "extensions/rf-feature-flags/README.md",
    "extensions/rf-helpers/README.md",
    "extensions/rf-horizon/README.md",
    "extensions/rf-http-client/README.md",
    "extensions/rf-octane/README.md",
    "extensions/rf-package-dev/README.md",
    "extensions/rf-passport/README.md",
    "extensions/rf-providers/README.md",
    "extensions/rf-sail/README.md",
    "extensions/rf-scheduler/README.md",
    "extensions/rf-search/README.md",
    "extensions/rf-socialite/README.md",
    "extensions/rf-telescope/README.md",
    "extensions/rf-testing/README.md",
    "extensions/rf-upload/README.md",
    "extensions/rf-vite/README.md",
    "crates/forge-cli/README.md",
    "crates/forge-cli/FORMAT.md",
    "crates/rf-collections/README.md",
    "crates/rf-core/README.md",
    "crates/rf-errors/README.md",
    "crates/rf-facades/README.md",
    "crates/rf-i18n/README.md",
    "crates/rf-logging/README.md",
    "crates/rf-mail/README.md",
    "crates/rf-notifications/README.md",
    "crates/rf-orm/README.md",
    "crates/rf-queue/README.md",
    "crates/rf-response/README.md",
    "crates/rf-sanctum/README.md",
    "crates/rf-tls/README.md",
    "crates/rf-validation/README.md",
)


# These are the areas in the original 8/42 assessment. Review additions or
# removals explicitly so that dropping a partial row cannot improve the score.
PARITY_AREAS = (
    "Origin-aware request forgery protection",
    "Route jobs centrally by type",
    "Renew cache TTL",
    "JSON:API resource responses",
    "Controller, policy and job attributes",
    "AI SDK",
    "Semantic and vector search",
    "Installation, manifest, structure and starter application",
    "Configuration",
    "Request lifecycle and facade entry point",
    "Service container, providers and contracts",
    "Facades",
    "Routing, controllers and middleware",
    "Requests, responses and validation",
    "Views, Blade, frontend and asset bundling",
    "URL generation and signed routes",
    "Session and CSRF",
    "Exception responses, logging and context",
    "Console, helpers, strings and collections",
    "Async concurrency and processes",
    "Broadcasting and events",
    "Cache and rate limiting",
    "File storage and image manipulation",
    "HTTP client",
    "Localization",
    "Mail and notifications",
    "Queues, scheduling and search",
    "Packages and agent-assisted development",
    "Deployment",
    "Authentication and hashing",
    "Authorization",
    "Email verification and password reset",
    "Application encryption",
    "SQL connections and query builder",
    "Migrations, seeding and pagination",
    "Redis and MongoDB",
    "Eloquent CRUD, relationships, collections and casts",
    "API resources and factories",
    "HTTP, console, database, browser and mocking tools",
    "Cashier for Stripe and Paddle",
    "Dusk, Envoy and Horizon",
    "Fortify, Sanctum, Passport and Socialite",
    "Folio and Head",
    "Homestead, Sail and Valet",
    "Mix, Octane and Pint",
    "Pennant",
    "Precognition",
    "Prompts, Pulse, Reverb, Scout and Telescope",
    "Converse",
    "AI MCP, Boost and Agent Kit",
)


def parity_issues(document):
    rows = re.findall(
        r"^\| ([^|]+) \| (Implemented|Partial|Missing) \| ([^|]+) \|$", document, re.M,
    )
    names = Counter(name for name, _, _ in rows)
    for name in Counter(PARITY_AREAS) - names:
        yield f"Missing Laravel 13 area: {name}"
    for name in names - Counter(PARITY_AREAS):
        yield f"Unexpected or repeated Laravel 13 area: {name}"
    counts = Counter(status for _, status, _ in rows)
    expected = (
        f"**{counts['Implemented']} implemented, {counts['Partial']} partial, "
        f"{counts['Missing']} missing** across the original {len(PARITY_AREAS)} application areas."
    )
    if document.splitlines()[2:3] != [expected]:
        yield f"Expected Laravel 13 inventory totals: {expected}"
    for name, status, body in rows:
        if status == "Missing":
            continue
        if not re.search(r"\[Guide\]\(LARAVEL_13_[A-Z]+\.md\)", body):
            yield f"Missing contract guide for {name}"
        if not any(evidence_file(path) for path in re.findall(r"\]\(\.\./([^)\s#]+)\)", body)):
            yield f"Missing executable evidence for {name}"


def evidence_file(relative):
    path = (ROOT / relative).resolve()
    if not path.is_relative_to(ROOT) or not path.is_file():
        return False
    if path.suffix == ".rs":
        return bool(re.search(r"#\[(?:[\w:]+::)?test(?:\(|\])", path.read_text(encoding="utf-8")))
    return (
        path.is_relative_to(ROOT / "scripts")
        and path.suffix in (".py", ".sh")
        and path.stat().st_size > 0
    )


def issues():
    yield from parity_issues((ROOT / "docs/LARAVEL_13_PARITY.md").read_text(encoding="utf-8"))
    tiers = {}
    for directory in ("crates", "extensions"):
        for path in sorted((ROOT / directory).glob("*/Cargo.toml")):
            package = tomllib.loads(path.read_text(encoding="utf-8"))["package"]
            name = package["name"]
            if name in tiers:
                yield f"Duplicate manifest name {name}"
            tiers[name] = package.get("metadata", {}).get("rustforge", {}).get("tier")

    inventory = (ROOT / "docs/TIERS.md").read_text(encoding="utf-8")
    seen = set()
    for name, tier in re.findall(
        r"^\| `([^`]+)` \| (stable|beta|experimental|stub) \|", inventory, re.M
    ):
        if name in seen:
            yield f"Duplicate row for {name}"
        if tiers.get(name) != tier:
            yield f"Check tier for {name} (table {tier}, manifest {tiers.get(name)})"
        seen.add(name)
    for name in sorted(tiers.keys() - seen):
        yield f"Missing docs/TIERS.md row for {name}"
    headings = {
        "stable": "Stable crates",
        "beta": "Beta crates",
        "experimental": "Experimental crates",
        "stub": "Compatibility packages marked stub",
    }
    counts = Counter(tiers.values())
    for tier, heading in headings.items():
        if f"## {heading} ({counts[tier]})\n" not in inventory:
            yield f"Expected {counts[tier]} packages under {heading}"
    if f"{len(tiers)} packages in these two directories" not in inventory:
        yield f"Expected {len(tiers)} packages in the support inventory"

    for guide in GUIDES:
        path = ROOT / guide
        if not path.is_file():
            yield f"Missing {guide}"
            continue
        fenced = False
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            if line.lstrip().startswith(("```", "~~~")):
                fenced = not fenced
                continue
            if fenced:
                continue
            for target in re.findall(r"\]\(([^\s)]+)\)", line):
                url = urlsplit(target)
                if url.scheme or url.netloc or not url.path:
                    continue
                resolved = (path.parent / unquote(url.path)).resolve()
                if not resolved.is_relative_to(ROOT) or not resolved.exists():
                    yield f"{guide} line {number} has an unresolved link to {target}"


if __name__ == "__main__":
    errors = list(issues())
    if errors:
        print("\n".join(errors), file=sys.stderr)
        sys.exit(1)
    print("Release guide links and support inventory match this checkout.")
