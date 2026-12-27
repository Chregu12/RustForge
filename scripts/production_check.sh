#!/usr/bin/env bash

# RustForge Production Verification Script
# Local release checks and optional reports. See docs/RELEASE_VERIFICATION.md.

set -euo pipefail
cd "$(dirname "$0")/.."
if [[ "$#" -eq 1 && "$1" == "--list" ]]; then
    cargo production-check --list
    printf '%s\n' 'Also checks package tiers, release guides and local build artifacts.'
    printf '%s\n' 'Runs available dependency, coverage and Docker tools.'
    exit 0
elif [[ "$#" -ne 0 ]]; then
    echo 'Usage: scripts/production_check.sh [--list]' >&2
    exit 2
fi
# Avoid clobbering concurrent runs or following a pre-existing shared log.
logs="$(mktemp -d "${TMPDIR:-/tmp}/rustforge-check.XXXXXXXX")"
printf 'Verification logs are in %s\n' "$logs"

# Colors for output
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m' # No Color

# Counters
PASSED=0
FAILED=0
WARNINGS=0

# Helper functions
print_header() {
    echo -e "\n${BLUE}===========================================================${NC}"
    echo -e "${BLUE}$1${NC}"
    echo -e "${BLUE}===========================================================${NC}\n"
}

print_check() {
    echo -e "${YELLOW}[CHECK]${NC} $1"
}

print_success() {
    echo -e "${GREEN}[PASS]${NC} $1"
    PASSED=$((PASSED + 1))
}

print_error() {
    echo -e "${RED}[FAIL]${NC} $1"
    FAILED=$((FAILED + 1))
}

print_warning() {
    echo -e "${YELLOW}[WARN]${NC} $1"
    WARNINGS=$((WARNINGS + 1))
}

# Check if a command exists
command_exists() {
    command -v "$1" >/dev/null 2>&1
}

# Main checks
print_header "RustForge Production Verification"

# 1. Check Rust toolchain
print_check "Verifying Rust toolchain..."
if command_exists rustc; then
    RUST_VERSION=$(rustc --version)
    print_success "Rust installed: $RUST_VERSION"
else
    print_error "Rust is not installed"
    exit 1
fi

if command_exists cargo; then
    CARGO_VERSION=$(cargo --version)
    print_success "Cargo installed: $CARGO_VERSION"
else
    print_error "Cargo is not installed"
    exit 1
fi

# 2. Check project structure
print_check "Verifying project structure..."
if [ -f "Cargo.toml" ]; then
    print_success "Cargo.toml found"
else
    print_error "Cargo.toml not found"
fi

if [ -d "crates" ]; then
    print_success "Crates directory found"
else
    print_error "Crates directory not found"
fi

# Use the same required checks on POSIX, Linux CI and Windows.
# The alias stops on the first failed command, including missing audit tools.
print_check "Running the workspace production checks..."
if cargo production-check 2>&1 | tee "$logs/production.log"; then
    print_success "Required workspace checks passed"
else
    print_error "Workspace checks failed. See $logs/production.log"
    exit 1
fi
bash scripts/check-tiers.sh
python3 scripts/check-release-docs.py
python3 -B scripts/test-staging.py
if [[ "$(uname -s)" == "Linux" || "$(uname -s)" == "Darwin" ]]; then
    python3 -B scripts/test-staging-vm.py
fi

print_check "Checking dependencies..."
if cargo tree --locked --workspace --all-features > "$logs/deps.log" 2>&1; then
    print_success "Dependency tree generated"
else
    print_warning "Could not generate dependency tree"
fi

# 11. Check for outdated dependencies
if command_exists cargo-outdated; then
    print_check "Checking for outdated dependencies..."
    if cargo outdated --root-deps-only > "$logs/outdated.log" 2>&1; then
        OUTDATED_COUNT=$(wc -l < "$logs/outdated.log")
        if [ "$OUTDATED_COUNT" -gt 5 ]; then
            print_warning "$OUTDATED_COUNT outdated dependencies found"
        else
            print_success "Dependencies are up to date"
        fi
    fi
else
    print_warning "cargo-outdated not installed. Run: cargo install cargo-outdated"
fi

# Use Cargo's resolved target directory, including CARGO_TARGET_DIR overrides.
target_dir="$(cargo metadata --locked --no-deps --format-version 1 |
    python3 -c 'import json,sys;print(json.load(sys.stdin)["target_directory"])')"
python3 -B scripts/check-laravel13-helpers.py --docs "$target_dir/doc"
for name in forge reference-app rf-transport; do
    binary="$target_dir/release/$name"
    if [[ -f "$binary.exe" ]]; then
        binary="$binary.exe"
    fi
    if [[ ! -f "$binary" ]]; then
        print_error "Missing required release artifact $name"
        exit 1
    fi
    print_success "$(du -h "$binary")"
done

# 15. Check test coverage (if tarpaulin is installed)
if command_exists cargo-tarpaulin; then
    print_check "Generating test coverage report..."
    if cargo tarpaulin --workspace --all-features --out Xml > "$logs/coverage.log" 2>&1; then
        print_success "Coverage report generated"
    else
        print_warning "Could not generate coverage report"
    fi
else
    print_warning "cargo-tarpaulin not installed. Install with: cargo install cargo-tarpaulin"
fi

# 17. Verify .env.example exists
print_check "Checking for .env.example..."
if [ -f ".env.example" ]; then
    print_success ".env.example found"
else
    print_warning ".env.example not found"
fi

# 18. Check README
print_check "Checking for README.md..."
if [ -f "README.md" ]; then
    README_SIZE=$(wc -l < README.md)
    if [ "$README_SIZE" -gt 50 ]; then
        print_success "README.md found ($README_SIZE lines)"
    else
        print_warning "README.md is too short ($README_SIZE lines)"
    fi
else
    print_error "README.md not found"
fi

# 19. Check LICENSE
print_check "Checking for LICENSE..."
if [ -f "LICENSE" ] || [ -f "LICENSE-MIT" ] || [ -f "LICENSE-APACHE" ]; then
    print_success "License file(s) found"
else
    print_warning "No license file found"
fi

# 20. Check GitHub Actions workflows
print_check "Checking GitHub Actions workflows..."
if [ -d ".github/workflows" ]; then
    WORKFLOW_COUNT=$(find .github/workflows -name "*.yml" -o -name "*.yaml" | wc -l)
    if [ "$WORKFLOW_COUNT" -gt 0 ]; then
        print_success "Found $WORKFLOW_COUNT GitHub Actions workflows"
    else
        print_warning "No GitHub Actions workflows found"
    fi
else
    print_warning ".github/workflows directory not found"
fi

# 21. Check Docker support
print_check "Checking for Dockerfile..."
if [ -f "Dockerfile" ]; then
    # ZIP tools and Windows checkouts can materialize the symlink as text.
    alias_path=examples/reference-app/Dockerfile
    if cmp -s Dockerfile "$alias_path" || {
        [[ ! -L "$alias_path" && -f "$alias_path" ]] &&
            [[ "$(cat "$alias_path")" == "../../Dockerfile" ]]
    }; then
        print_success "Reference application points to the root Dockerfile"
    else
        print_error "Root Dockerfile differs from examples/reference-app/Dockerfile"
    fi
    if command_exists docker; then
        print_check "Testing Docker build..."
        if docker build --iidfile "$logs/docker-image-id" . > "$logs/docker-build.log" 2>&1; then
            print_success "Docker image builds successfully"
        else
            print_error "Docker build failed. Check $logs/docker-build.log"
        fi
    else
        print_warning "Docker not installed, skipping build test"
    fi
else
    print_warning "Dockerfile not found"
fi

# 22. Check benchmarks
print_check "Checking for benchmarks..."
if [ -d "benches" ]; then
    BENCH_COUNT=$(find benches -name "*.rs" | wc -l)
    if [ "$BENCH_COUNT" -gt 0 ]; then
        print_success "Found $BENCH_COUNT benchmark files"
    else
        print_warning "No benchmark files found"
    fi
else
    print_warning "benches directory not found"
fi

# Summary
print_header "Verification Summary"
echo -e "${GREEN}Passed:${NC} $PASSED"
echo -e "${YELLOW}Warnings:${NC} $WARNINGS"
echo -e "${RED}Failed:${NC} $FAILED"

if [ $FAILED -eq 0 ]; then
    echo -e "\n${GREEN}✓ Production verification completed successfully!${NC}"
    echo -e "${GREEN}Local checks completed. Verify native platform, backend and deployment results separately.${NC}"
    exit 0
else
    echo -e "\n${RED}✗ Production verification failed!${NC}"
    echo -e "${RED}Please fix the issues above before deploying to production.${NC}"
    exit 1
fi
