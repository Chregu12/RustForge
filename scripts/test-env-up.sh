#!/bin/bash
# Start test environment services

set -e

SCRIPT_DIR="$( cd "$( dirname "${BASH_SOURCE[0]}" )" && pwd )"
PROJECT_ROOT="$( cd "$SCRIPT_DIR/.." && pwd )"

echo "🚀 Starting RustForge Test Environment..."
echo ""

# Check if Docker is running
if ! docker info > /dev/null 2>&1; then
    echo "❌ Error: Docker is not running"
    echo "Please start Docker and try again"
    exit 1
fi

# Use the same disposable S3 fixture as the live CI job.
cd "$PROJECT_ROOT"
docker compose -f docker-compose.test.yml -f docker-compose.ci.yml \
    up -d --wait --wait-timeout 90 redis postgres mailhog s3

# A running S3 endpoint can return 403 for anonymous requests.
for attempt in {1..60}; do
    if curl -s --max-time 3 -o /dev/null http://127.0.0.1:9000/; then
        echo "  S3 endpoint is responding"
        break
    fi
    if [[ $attempt == 60 ]]; then
        echo "S3 endpoint did not start" >&2
        exit 1
    fi
    sleep 1
done

echo ""
echo "📊 Service URLs:"
echo "  - Redis: redis://localhost:6379"
echo "  - PostgreSQL: postgresql://rustforge:testpass@localhost:5432/rustforge_test?sslmode=disable"
echo "  - MailHog UI: http://localhost:8025"
echo "  - MailHog SMTP: 127.0.0.1:${RF_TEST_SMTP_PORT:-1025}"
if [[ ${RF_TEST_SMTP_PORT:-1025} != 1025 ]]; then
    echo "  export RF_SMTP_TEST_ADDR=127.0.0.1:$RF_TEST_SMTP_PORT"
fi
echo "  - S3: http://127.0.0.1:9000 (disposable test-bucket)"
echo ""
echo "🧪 Run tests with: cargo test --locked --workspace --lib --tests"
echo "🛑 Stop services with: ./scripts/test-env-down.sh"
echo ""
