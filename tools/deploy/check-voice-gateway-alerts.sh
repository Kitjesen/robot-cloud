#!/usr/bin/env bash
set -euo pipefail

# Production health, circuit-breaker, stream-saturation & upstream-error monitor
# for doso-voice-gateway (cron / systemd timer).
#
# Supports Feishu, DingTalk, or generic JSON webhook with alert dedup cooldown:
#   export DOSO_ALERT_WEBHOOK_URL="https://open.feishu.cn/open-apis/bot/v2/hook/..."
#   export DOSO_ALERT_WEBHOOK_TYPE="feishu"   # feishu | dingtalk | generic (auto-detected from URL)
#   export DOSO_ALERT_COOLDOWN_SEC="300"

BASE_URL="${DOSO_VOICE_LOCAL_URL:-http://127.0.0.1:8150}"
MAX_ACTIVE_RATIO_PCT="${DOSO_VOICE_ALERT_STREAM_PCT:-80}"
MAX_UPSTREAM_ERR_DELTA="${DOSO_VOICE_ALERT_ERR_DELTA:-5}"
WEBHOOK_URL="${DOSO_ALERT_WEBHOOK_URL:-}"
WEBHOOK_TYPE="${DOSO_ALERT_WEBHOOK_TYPE:-auto}"
COOLDOWN_SEC="${DOSO_ALERT_COOLDOWN_SEC:-300}"
STATE_FILE="${DOSO_ALERT_STATE_FILE:-/run/doso-voice-alert.state}"

detect_webhook_type() {
    if [ "$WEBHOOK_TYPE" != "auto" ]; then
        printf '%s' "$WEBHOOK_TYPE"
        return
    fi
    case "$WEBHOOK_URL" in
        *feishu.cn*|*larksuite.com*) printf 'feishu' ;;
        *dingtalk.com*) printf 'dingtalk' ;;
        *) printf 'generic' ;;
    esac
}

notify() {
    local msg="$1"
    printf '[ALERT] %s\n' "$msg" >&2
    test -n "$WEBHOOK_URL" || return 0

    local now last_ts=0
    now="$(date +%s)"
    if [ -f "$STATE_FILE" ]; then
        last_ts="$(awk 'NR==1{print $1}' "$STATE_FILE" 2>/dev/null || echo 0)"
    fi
    if [ $((now - last_ts)) -lt "$COOLDOWN_SEC" ]; then
        return 0
    fi
    printf '%s\n' "$now" > "$STATE_FILE" 2>/dev/null || true

    local wtype payload
    wtype="$(detect_webhook_type)"
    payload="$(python3 - "$wtype" "$msg" <<'PY'
import json, sys
wt, msg = sys.argv[1], "[DOSO Voice Gateway] " + sys.argv[2]
if wt == "feishu":
    print(json.dumps({"msg_type": "text", "content": {"text": msg}}, ensure_ascii=False))
elif wt == "dingtalk":
    print(json.dumps({"msgtype": "text", "text": {"content": msg}}, ensure_ascii=False))
else:
    print(json.dumps({"service": "doso-voice-gateway", "severity": "critical", "message": msg}, ensure_ascii=False))
PY
)"
    curl -sS -m 5 -X POST "$WEBHOOK_URL" -H 'Content-Type: application/json' -d "$payload" >/dev/null || true
}

health="$(curl -sS -m 3 "$BASE_URL/voice/healthz" || true)"
if [ -z "$health" ]; then
    notify "doso-voice-gateway unreachable at $BASE_URL/voice/healthz"
    exit 1
fi
metrics="$(curl -sS -m 3 "$BASE_URL/metrics" || true)"

set +e
check_out="$(python3 - "$health" "$metrics" "$MAX_ACTIVE_RATIO_PCT" "$MAX_UPSTREAM_ERR_DELTA" <<'PY'
import json, sys

data = json.loads(sys.argv[1])
metrics = json.loads(sys.argv[2]) if sys.argv[2].strip() else {}
max_pct = int(sys.argv[3])
max_err = int(sys.argv[4])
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
up_err = int(metrics.get("upstream_errors") or 0)
if up_err >= max_err:
    alerts.append(f"upstream_errors elevated: {up_err}")

if alerts:
    print("; ".join(alerts))
    sys.exit(2)
daily = metrics.get("daily_usage") or {}
print(
    f"OK uptime={data.get('uptime_sec')}s active_streams={cur}/{cap} "
    f"upstream_errors={up_err} tokens_today={daily.get('total_tokens_today', 0)} "
    f"cached_tokens={daily.get('total_cached_tokens_today', 0)}"
)
PY
)"
rc=$?
set -e

printf '%s\n' "$check_out"
if [ "$rc" -ne 0 ]; then
    notify "$check_out"
    exit "$rc"
fi
