#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
KOKORO_DIR="$ROOT_DIR/kokoro-fastapi"

if [[ ! -d "$KOKORO_DIR/.venv" ]]; then
  echo "Kokoro virtualenv not found at $KOKORO_DIR/.venv"
  exit 1
fi

cleanup() {
  if [[ -n "${KOKORO_PID:-}" ]]; then
    kill "$KOKORO_PID" 2>/dev/null || true
  fi
}
trap cleanup EXIT INT TERM

echo "Starting Kokoro-FastAPI (Apple Silicon MPS) on :8880..."
(
  cd "$KOKORO_DIR"
  export USE_GPU=true
  export ENABLE_INNO_TUNER=false
  export PYTHONPATH="$KOKORO_DIR:$KOKORO_DIR/api"
  export MODEL_DIR="src/models"
  export VOICES_DIR="src/voices/v1_0"
  export WEB_PLAYER_PATH="$KOKORO_DIR/web"
  export DEVICE_TYPE=mps
  export PYTORCH_ENABLE_MPS_FALLBACK=1

  if [[ ! -f "$KOKORO_DIR/api/src/models/v1_0/kokoro-v1_0.pth" ]]; then
    "$KOKORO_DIR/.venv/bin/python" docker/scripts/download_model.py --output api/src/models/v1_0
  fi

  export HF_HUB_OFFLINE=1
  exec "$KOKORO_DIR/.venv/bin/uvicorn" api.src.main:app --host 0.0.0.0 --port 8880
) &
KOKORO_PID=$!

echo "Waiting for Kokoro-FastAPI to become ready..."
for _ in $(seq 1 60); do
  if curl -fsS http://127.0.0.1:8880/v1/audio/voices >/dev/null 2>&1; then
    break
  fi
  sleep 1
done

echo "Starting Navidrome AI DJ on :8787..."
cd "$ROOT_DIR"
exec cargo run --offline
