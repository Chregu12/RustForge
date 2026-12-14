#!/usr/bin/env bash

# Local evidence for a release review. Neither mode approves a deployment.

set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

if [[ $# == 1 && $1 == --postgres-local ]]; then
    # Exercise one build throughout. Cargo uses the same output name for
    # releases built with different features, so keep a private copy.
    for command in cargo python3 redis-server redis-cli; do
        command -v "$command" >/dev/null || { echo "Missing $command" >&2; exit 1; }
    done
    cargo audit --version
    if [[ -z "${RF_PG_BIN:-}" ]] && ! command -v pg_config >/dev/null; then
        echo "Set RF_PG_BIN to the directory containing PostgreSQL server tools." >&2
        exit 1
    fi
    pg_bin="${RF_PG_BIN:-$(pg_config --bindir)}"
    for command in initdb pg_ctl psql pg_dump pg_restore createdb; do
        [[ -x "$pg_bin/$command" ]] || { echo "Missing $pg_bin/$command" >&2; exit 1; }
    done
    unset SMOKE_PORT
    python3 scripts/check-reference-dependencies.py
    cargo build --locked --release -p reference-app --no-default-features
    work="$(mktemp -d)"
    binary="$work/reference-app"
    trap 'rm -f "$binary"; rmdir "$work"' EXIT
    cp "${CARGO_TARGET_DIR:-target}/release/reference-app" "$binary"
    python3 scripts/reference-app-smoke.py "$binary" --postgres-bin "$pg_bin"
    python3 scripts/reference-app-replicas.py "$binary" --postgres-bin "$pg_bin"
    python3 scripts/reference-app-load.py "$binary" --postgres-bin "$pg_bin" --rounds 10
    echo "PostgreSQL and local file checks passed. Review workspace audits and staging separately."
    exit 0
elif (( $# )); then
    echo "Usage: bash scripts/production_check.sh [--postgres-local]" >&2
    [[ $# == 1 && $1 == --help ]] && exit 0
    exit 2
fi

logs="$(mktemp -d)"
echo "Workspace check logs in $logs"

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

# 3. Build all crates
print_check "Building all crates..."
if cargo build --locked --workspace --all-features 2>&1 | tee "$logs/build.log"; then
    print_success "All crates built successfully"
else
    print_error "Build failed. Check $logs/build.log for details"
fi

# 4. Build release
print_check "Building release version..."
if cargo build --locked --workspace --all-features --release 2>&1 | tee "$logs/build-release.log"; then
    print_success "Release build successful"
else
    print_error "Release build failed. Check $logs/build-release.log for details"
fi

# 5. Run tests
print_check "Running test suite..."
if cargo test --locked --workspace --all-features 2>&1 | tee "$logs/test.log"; then
    print_success "All tests passed"
else
    print_error "Some tests failed. Check $logs/test.log for details"
fi

# 6. Run clippy
print_check "Running clippy (strict mode)..."
if cargo clippy --locked --workspace --all-features --all-targets -- -D warnings 2>&1 | tee "$logs/clippy.log"; then
    print_success "Clippy checks passed (zero warnings)"
else
    print_warning "Clippy found issues. Check $logs/clippy.log for details"
fi

# 7. Check formatting
print_check "Checking code formatting..."
if cargo fmt --all -- --check 2>&1 | tee "$logs/fmt.log"; then
    print_success "Code formatting is correct"
else
    print_warning "Code formatting issues found. Run 'cargo fmt' to fix"
fi

# 8. Build documentation
print_check "Building documentation..."
if cargo doc --locked --workspace --all-features --no-deps 2>&1 | tee "$logs/doc.log"; then
    print_success "Documentation built successfully"
else
    print_error "Documentation build failed. Check $logs/doc.log for details"
fi

# 9. Security audit
print_check "Running security audit..."
if cargo audit --version; then
    if cargo audit 2>&1 | tee "$logs/audit.log"; then
        print_success "Configured workspace audit passed"
    else
        print_error "Workspace audit failed. Check $logs/audit.log for details"
    fi
else
    print_error "Missing cargo-audit"
fi
if cargo deny --locked check 2>&1 | tee "$logs/deny.log"; then
    print_success "Dependency policy passed"
else
    print_error "Dependency policy check failed. Check $logs/deny.log for details"
fi

# 10. Check dependencies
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

# 12. Check binary size
print_check "Checking binary sizes..."
for name in forge reference-app; do
    binary="${CARGO_TARGET_DIR:-target}/release/$name"
    if [[ -f "$binary.exe" && ! -f "$binary" ]]; then
        binary="$binary.exe"
    fi
    if [[ -f "$binary" ]]; then
        print_success "$name size in bytes: $(wc -c < "$binary")"
    else
        print_error "Release binary not found at $binary"
    fi
done

# 13. Check for TODO/FIXME comments
print_check "Checking for TODO/FIXME comments..."
TODO_COUNT=$(grep -r "TODO\|FIXME" crates/ --include="*.rs" | wc -l || echo 0)
if [ "$TODO_COUNT" -gt 0 ]; then
    print_warning "Found $TODO_COUNT TODO/FIXME comments in code"
else
    print_success "No TODO/FIXME comments found"
fi

# 14. Check for debug prints
print_check "Checking for debug prints..."
DEBUG_PRINTS=$(grep -r "println!\|dbg!\|eprintln!" crates/ --include="*.rs" | grep -v "test" | wc -l || echo 0)
if [ "$DEBUG_PRINTS" -gt 0 ]; then
    print_warning "Found $DEBUG_PRINTS debug print statements"
else
    print_success "No debug print statements found"
fi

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

# 16. Check for unsafe code
print_check "Checking for unsafe code..."
UNSAFE_COUNT=$(grep -r "unsafe" crates/ --include="*.rs" | grep -v "test" | wc -l || echo 0)
if [ "$UNSAFE_COUNT" -gt 0 ]; then
    print_warning "Found $UNSAFE_COUNT uses of unsafe code"
else
    print_success "No unsafe code found"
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
    if cmp -s Dockerfile examples/reference-app/Dockerfile; then
        print_success "Dockerfile matches the reference application"
    else
        print_error "Root Dockerfile differs from examples/reference-app/Dockerfile"
    fi
    if command_exists docker; then
        print_check "Testing Docker build..."
        if docker build --iidfile "$logs/image-id" . > "$logs/docker-build.log" 2>&1; then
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
    echo "Review warnings, the selected build and staging checks before deploying."
    exit 0
else
    echo -e "\n${RED}✗ Production verification failed!${NC}"
    echo -e "${RED}Please fix the issues above before deploying to production.${NC}"
    exit 1
fi
