#!/bin/bash
set -e

echo "🚀 Moatless Docker Compose Setup"
echo "======================================"
echo ""

# Check prerequisites
echo "🔍 Checking prerequisites..."
command -v docker >/dev/null 2>&1 || { echo "❌ Docker is required but not installed. Visit https://docs.docker.com/get-docker/"; exit 1; }
command -v docker-compose >/dev/null 2>&1 || command -v docker compose >/dev/null 2>&1 || { echo "❌ Docker Compose is required but not installed."; exit 1; }

# Get the directory where this script is located and change to it
# This ensures all relative paths (env files, data dirs) resolve correctly
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

# Detect docker-compose command (v1 vs v2)
if command -v docker-compose >/dev/null 2>&1; then
    DOCKER_COMPOSE="docker-compose"
else
    DOCKER_COMPOSE="docker compose"
fi

# Always use the compose file from the script's directory
COMPOSE_FILE="$SCRIPT_DIR/docker-compose.yml"

echo "✅ Docker and Docker Compose are installed"
echo ""

env_value() {
    sed -n "s|^$1=||p" ../.env | tail -n 1 | tr -d "\"'"
}

# Keep in step with `is_placeholder` in docker_install.py.
is_placeholder() {
    case "$1" in
        ""|your_*|your-*|https://your-*|moatless_secure_password_change_me|replace-with-at-least-12-characters) return 0 ;;
        *) return 1 ;;
    esac
}

# Set KEY to VALUE in .env when it is missing, empty or a shipped placeholder.
ensure_secret() {
    is_placeholder "$(env_value "$1")" || return 0
    if grep -q "^$1=" ../.env; then
        # `|` as the delimiter: neither hex nor base64 contains it.
        sed -i.bak "s|^$1=.*|$1=$2|" ../.env
        rm -f ../.env.bak
    else
        printf '\n%s=%s\n' "$1" "$2" >> ../.env
    fi
    echo "🔑 Generated $1"
}

ENV_CREATED=false
if [ ! -f ../.env ]; then
    echo "📝 Creating .env from template..."
    cp ../.env.example ../.env
    ENV_CREATED=true
fi
chmod 600 ../.env

ensure_secret TASK_TOKEN_SECRET "$(openssl rand -hex 32)"
ensure_secret SESSION_JWT_SECRET "$(openssl rand -hex 32)"
ensure_secret POSTGRES_PASSWORD "$(openssl rand -hex 32)"
case "$(env_value AUTH_PROVIDER)" in
    ""|local|none|disabled)
        # The backend never changes an existing admin's password, so a new value
        # here would hide that the published one still signs in.
        if [ -n "$(env_value ADMIN_PASSWORD)" ] && is_placeholder "$(env_value ADMIN_PASSWORD)"; then
            echo "⚠️  ADMIN_PASSWORD is a published example value and was kept. If the stack has started"
            echo "   with it, change the admin's password in Moatless, because editing .env does not"
            echo "   change an existing account. Then put the new one in .env."
        else
            ensure_secret ADMIN_PASSWORD "$(openssl rand -hex 32)"
        fi
        ;;
esac
# The placeholder is a valid 32-byte key, so an existing install has encrypted
# its stored secrets with it, and a new key could not read them.
if [ "$ENV_CREATED" = true ]; then
    ensure_secret SECRETS_ENCRYPTION_KEY "$(openssl rand -base64 32)"
elif [ "$(env_value SECRETS_ENCRYPTION_KEY)" = "your_secrets_encryption_key_here" ]; then
    echo "⚠️  SECRETS_ENCRYPTION_KEY is the published placeholder. Replacing it makes stored"
    echo "   secrets unreadable: set a new key (openssl rand -base64 32), then add them again."
fi

if [ "$ENV_CREATED" = true ]; then
    echo ""
    echo "⚠️  IMPORTANT: You must edit .env and set the following required value:"
    echo ""
    echo "   CLAUDE_CODE_OAUTH_TOKEN - Get from https://claude.ai/settings/code"
    echo ""
    read -p "Press Enter to open .env in your editor..."
    ${EDITOR:-nano} ../.env
    echo ""
fi

# Validate required environment variables
echo "🔍 Validating configuration..."

# Source the env file
if [ -f ../.env ]; then
    set -a
    source ../.env
    set +a
fi

VALIDATION_FAILED=false

if [ -z "$CLAUDE_CODE_OAUTH_TOKEN" ] || [ "$CLAUDE_CODE_OAUTH_TOKEN" = "your_claude_oauth_token_here" ]; then
    echo "❌ CLAUDE_CODE_OAUTH_TOKEN is required. Get token by running claude setup-token"
    VALIDATION_FAILED=true
fi

if [ -z "$TASK_TOKEN_SECRET" ] || [ "$TASK_TOKEN_SECRET" = "your_task_token_secret_here" ]; then
    echo "❌ TASK_TOKEN_SECRET is required. Generate with: openssl rand -hex 32"
    VALIDATION_FAILED=true
fi

if [ "$VALIDATION_FAILED" = true ]; then
    echo ""
    echo "Please edit .env and set the required values, then run this script again."
    exit 1
fi

echo "✅ Configuration validated"
echo ""

# Create data directory with per-task subdirectory
echo "📁 Creating data directories..."
mkdir -p ./data/tasks
echo "✅ Data directories created:"
echo "   - ./data (base directory)"
echo "   - ./data/tasks (per-task storage)"
echo ""

# Pull images
echo "📥 Pulling Docker images..."
$DOCKER_COMPOSE -f "$COMPOSE_FILE" --env-file ../.env pull

echo ""
echo "🐘 Starting PostgreSQL..."
$DOCKER_COMPOSE -f "$COMPOSE_FILE" --env-file ../.env up -d postgres
# Postgres reads POSTGRES_PASSWORD only when it creates its volume, so an
# existing volume needs the role's password set, or the backend is locked out.
in_postgres() {
    $DOCKER_COMPOSE -f "$COMPOSE_FILE" --env-file ../.env exec -T postgres sh -c "$1"
}
ELAPSED=0
# Over TCP: the server that initializes a new volume listens on the socket only.
until in_postgres 'pg_isready -q -h 127.0.0.1 -U "$POSTGRES_USER"' </dev/null; do
    [ $ELAPSED -ge 60 ] && { echo "❌ PostgreSQL did not become ready"; exit 1; }
    sleep 1; ELAPSED=$((ELAPSED + 1))
done
printf '%s\n' '\getenv password POSTGRES_PASSWORD' "ALTER ROLE CURRENT_USER PASSWORD :'password';" |
    in_postgres 'psql -q -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$POSTGRES_DB"'

echo ""
echo "🐳 Starting services with Docker Compose..."
$DOCKER_COMPOSE -f "$COMPOSE_FILE" --env-file ../.env up -d

echo ""
echo "⏳ Waiting for services to be healthy..."
sleep 5

# Show service status
$DOCKER_COMPOSE -f "$COMPOSE_FILE" --env-file ../.env ps

echo ""
echo "✅ Setup complete!"
echo ""
echo "🌐 Services are running:"
echo "   - Backend:  http://localhost:${BACKEND_PORT:-8080}"
case "${AUTH_PROVIDER:-}" in
    ""|local|none|disabled) echo "   - Sign in as ${ADMIN_EMAIL:-admin@localhost} with ADMIN_PASSWORD from .env" ;;
esac
echo ""
echo "📊 Useful commands:"
echo "   View logs:        $DOCKER_COMPOSE -f \"$COMPOSE_FILE\" --env-file ../.env logs -f"
echo "   View backend:     $DOCKER_COMPOSE -f \"$COMPOSE_FILE\" --env-file ../.env logs -f backend"
echo "   Stop services:    $DOCKER_COMPOSE -f \"$COMPOSE_FILE\" --env-file ../.env down"
echo "   Restart services: $DOCKER_COMPOSE -f \"$COMPOSE_FILE\" --env-file ../.env restart"
echo "   Health check:     $SCRIPT_DIR/docker-compose-verify.sh"
echo ""
echo "📖 For more information, see docker-compose/README.md"
