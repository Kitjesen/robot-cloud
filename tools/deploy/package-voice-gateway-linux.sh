#!/usr/bin/env bash
set -euo pipefail

export PATH="$HOME/.cargo/bin:$PATH"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$REPO_ROOT"

TARGET_DIR="${DOSO_VG_LINUX_TARGET:-/tmp/doso-vg-linux-target}"
CARGO_TARGET_DIR="$TARGET_DIR" cargo build --release -p doso-voice-gateway

BIN="$TARGET_DIR/release/doso-voice-gateway"
file "$BIN"
ls -lh "$BIN"
ldd "$BIN" || true

# Real Linux smoke test before packaging
DOSO_VOICE_GATEWAY_BIND=127.0.0.1:18150 DOSO_VOICE_SHARED_TOKEN=linux-smoke-tok "$BIN" >/tmp/vg-smoke.log 2>&1 &
PID=$!
trap 'kill "$PID" 2>/dev/null || true' EXIT
sleep 0.5
curl -fsS http://127.0.0.1:18150/voice/healthz
printf '\n'
CODE="$(curl -s -o /dev/null -w '%{http_code}' -X POST http://127.0.0.1:18150/voice/v1/chat/completions -H 'Content-Type: application/json' -d '{}')"
test "$CODE" = "401"
printf 'LINUX RELEASE BINARY SMOKE OK (healthz=200, unauth=401)\n'
kill "$PID" 2>/dev/null || true
wait "$PID" 2>/dev/null || true

STAGE=/tmp/doso-voice-gateway-x86_64
rm -rf "$STAGE"
mkdir -p "$STAGE"
cp "$BIN" "$STAGE/doso-voice-gateway"
cp cloud/voice-gateway/doso-voice-gateway.service "$STAGE/"
cp cloud/voice-gateway/env.example "$STAGE/"
cp cloud/voice-gateway/devices.example.json "$STAGE/"
cp cloud/voice-gateway/remote-config.example.json "$STAGE/"
cp cloud/voice-gateway/nginx-voice-gateway.conf "$STAGE/"
cp tools/deploy/install-voice-gateway.sh "$STAGE/"
cp tools/deploy/configure-voice-gateway.sh "$STAGE/"
cp tools/deploy/check-voice-gateway-alerts.sh "$STAGE/"
sed -i 's/\r$//' "$STAGE"/*.sh "$STAGE"/*.service "$STAGE"/*.conf "$STAGE/env.example" "$STAGE"/*.json
chmod 755 "$STAGE/doso-voice-gateway" "$STAGE"/*.sh
(cd "$STAGE" && sha256sum doso-voice-gateway > doso-voice-gateway.sha256)

OUT_DIR="$REPO_ROOT/artifacts/robot-cloud/releases"
mkdir -p "$OUT_DIR"
tar -C /tmp -czf "$OUT_DIR/doso-voice-gateway-x86_64.tar.gz" doso-voice-gateway-x86_64
(cd "$OUT_DIR" && sha256sum doso-voice-gateway-x86_64.tar.gz > doso-voice-gateway-x86_64.tar.gz.sha256)

printf '=== PACKAGE EVIDENCE ===\n'
cat "$STAGE/doso-voice-gateway.sha256"
cat "$OUT_DIR/doso-voice-gateway-x86_64.tar.gz.sha256"
ls -lh "$OUT_DIR/doso-voice-gateway-x86_64.tar.gz"
