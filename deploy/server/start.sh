#!/usr/bin/env sh
set -eu

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(CDPATH= cd -- "$SCRIPT_DIR/../.." && pwd)
ENV_FILE="$SCRIPT_DIR/server.env"

if [ ! -f "$ENV_FILE" ]; then
  echo "missing $ENV_FILE"
  echo "run: cp $SCRIPT_DIR/server.env.example $ENV_FILE"
  exit 1
fi

echo "pull latest code from git..."
git -C "$REPO_ROOT" pull --ff-only

cd "$SCRIPT_DIR"
docker compose --env-file "$ENV_FILE" up -d --build
