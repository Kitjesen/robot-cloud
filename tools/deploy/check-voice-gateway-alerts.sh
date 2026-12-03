#!/usr/bin/env bash
set -euo pipefail

# Lightweight production health & SLA monitor for doso-voice-gateway (cron / systemd timer).
# Optional: export DOSO_ALERT_WEBHOOK_URL="https://oapi.dingtalk.com/robot/send?access_token=..."
BASE_URL="${DOSO_VOICE_LOCAL_URL:-http://127.0.0.1:8150}"
MAX_ACTIVE_RATIO_PCT="${DOSO_VOICE_ALERT_STREAM_PCT:-80}"
WEBHOOK_URL="${DOSO_ALERT_WEBHOOK_URL:-}"

notify() {
    local msg="$1"
    printf '[ALERT] %s\n' "$msg" >&2
    if test -n "$WEBHOOK_URL"; then
        curl -sS -m 5 -X POST "$WEBHOOK_URL" \
            -H 'Content-Type: application/json' \
            -d "$(python3 -c 'import json,sys; print(json.dumps({"msgtype":"text","text":{"content":"[DOSO Voice Gateway] " + sys.argv[1]}}))' "$msg")" >/dev/null || true
    fi
}

health="$(curl -sS -m 3 "$BASE_URL/voice/healthz" || true)"
if test -z "$health"; then
    notify "doso-voice-gateway unreachable at $BASE_URL/voice/healthz"
    exit 1
fi

python3 - "$health" "$MAX_ACTIVE_RATIO_PCT" <<'PY' || {
import json, sys
data = json.loads(sys.argv[1])
max_pct = int(sys.argv[2])
alerts = []
if not data.get("ok"):
    alerts.append("healthz ok=false")
for name, info in (data.get("circuits") or {}).items():
    if info.get("state") == "open":
        alerts.append(f"circuit OPEN for {name} (remaining={info.get('open_remaining_sec')}s)")
streams = data.get("active_streams") or {}
cur = int(streams.get("total") or 0)
cap = int(streams.get("max_total") or 0)
if cap > 0 and (cur * 100 / cap) >= max_pct:
    alerts.append(f"audio streams saturated: {cur}/{cap}")
if alerts:
    print("; ".join(alerts))
    sys.exit(2)
print(f"OK uptime={data.get('uptime_sec')}s active_streams={cur}/{cap}")
PY
    err_out="$?"
    if test "$err_out" -eq 2; then
        notify "health check degradation on $BASE_URL"
    fi
    exit "$err_out"
}
