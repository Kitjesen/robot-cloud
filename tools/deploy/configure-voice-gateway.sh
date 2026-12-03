#!/usr/bin/env bash
set -euo pipefail

# Configure upstream AI keys & HMAC token signing secret locally on Shanghai ECS
# and optionally start + smoke-verify doso-voice-gateway.
test "$(id -u)" -eq 0

start_service=false
if test "${1:-}" = "--start"; then
    start_service=true
elif test "${1:-}" != ""; then
    printf 'usage: %s [--start]\n' "$0" >&2
    exit 2
fi

config_dir=/etc/doso/robot-cloud/voice-gateway
env_file="$config_dir/voice-gateway.env"
devices_file="$config_dir/devices.json"
remote_cfg_file="$config_dir/remote-config.json"

test -f "$devices_file"
python3 -m json.tool "$devices_file" >/dev/null
test -f "$remote_cfg_file"
python3 -m json.tool "$remote_cfg_file" >/dev/null

# Preserve existing HMAC signing secret across re-runs unless unset
existing_hmac=""
if test -f "$env_file"; then
    existing_hmac="$(grep -E '^DOSO_VOICE_TOKEN_SIGNING_SECRET=' "$env_file" | head -n 1 | cut -d= -f2- || true)"
fi

read -r -s -p 'DashScope API Key (required for LLM/VLM/Search/Realtime): ' dashscope_key
printf '\n'
read -r -p 'Volcengine Huoshan App ID: ' huoshan_app_id
read -r -s -p 'Volcengine Huoshan Access Token: ' huoshan_access_token
printf '\n'
read -r -s -p 'Optional Moonshot API Key (press Enter to skip): ' moonshot_key
printf '\n'

test -n "$dashscope_key" || { printf 'DASHSCOPE_API_KEY is required.\n' >&2; exit 1; }
test -n "$huoshan_app_id" || { printf 'HUOSHAN_APP_ID is required.\n' >&2; exit 1; }
test -n "$huoshan_access_token" || { printf 'HUOSHAN_ACCESS_TOKEN is required.\n' >&2; exit 1; }

if test -n "$existing_hmac"; then
    hmac_secret="$existing_hmac"
else
    hmac_secret="$(openssl rand -hex 32)"
fi

install -d -o root -g doso-cloud -m 750 "$config_dir"
install -d -o doso-cloud -g doso-cloud -m 750 /var/lib/doso-voice-gateway

umask 077
cat > "$env_file" <<EOF
DOSO_VOICE_GATEWAY_BIND=127.0.0.1:8150
DOSO_VOICE_STATE_DIR=/var/lib/doso-voice-gateway
DOSO_VOICE_DEVICE_REGISTRY=$devices_file
DOSO_VOICE_REMOTE_CONFIG=$remote_cfg_file
DOSO_VOICE_TOKEN_SIGNING_SECRET=$hmac_secret

DASHSCOPE_BASE_URL=https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions
DASHSCOPE_API_KEY=$dashscope_key
DOSO_VOICE_DASHSCOPE_FALLBACK_MODEL=qwen-flash
MOONSHOT_BASE_URL=https://api.moonshot.cn/v1/chat/completions
MOONSHOT_API_KEY=$moonshot_key

VOLC_ASR_WS_URL=wss://openspeech.bytedance.com/api/v3/sauc/bigmodel_async
VOLC_ASR_RESOURCE_ID=volc.seedasr.sauc.duration
HUOSHAN_WS_URL=wss://openspeech.bytedance.com/api/v3/tts/bidirection
HUOSHAN_RESOURCE_ID=volc.service_type.10029
HUOSHAN_APP_ID=$huoshan_app_id
HUOSHAN_ACCESS_TOKEN=$huoshan_access_token

DOSO_VOICE_REALTIME_WS_URL=wss://dashscope.aliyuncs.com/api-ws/v1/realtime
DOSO_VOICE_REALTIME_MODEL=qwen3-omni-flash-realtime

DOSO_VOICE_CHAT_TIMEOUT_SEC=90
DOSO_VOICE_WS_IDLE_TIMEOUT_SEC=90
DOSO_VOICE_MAX_BODY_BYTES=6291456
DOSO_VOICE_DEFAULT_RPM=60
DOSO_VOICE_DAILY_TOKEN_LIMIT=500000
DOSO_VOICE_DAILY_AUDIO_SEC_LIMIT=14400
DOSO_VOICE_MAX_ASR_PER_DEVICE=2
DOSO_VOICE_MAX_TTS_PER_DEVICE=2
DOSO_VOICE_MAX_REALTIME_PER_DEVICE=1
DOSO_VOICE_MAX_TOTAL_AUDIO_STREAMS=32
DOSO_VOICE_CB_THRESHOLD=3
DOSO_VOICE_CB_COOLDOWN_SEC=30
EOF

chown root:doso-cloud "$env_file"
chmod 640 "$env_file"
hmac_sha256="$(printf '%s' "$hmac_secret" | sha256sum | awk '{ print $1 }')"
unset dashscope_key huoshan_app_id huoshan_access_token moonshot_key hmac_secret existing_hmac

systemctl daemon-reload
if "$start_service"; then
    systemctl enable --now doso-voice-gateway.service
    sleep 1
    curl --fail --silent --show-error http://127.0.0.1:8150/voice/healthz
    printf '\n'
    unauth_code="$(curl -s -o /dev/null -w '%{http_code}' -X POST http://127.0.0.1:8150/voice/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"qwen3.5-flash","messages":[]}')"
    test "$unauth_code" = "401" || { printf 'Expected 401 on unauthenticated chat, got %s\n' "$unauth_code" >&2; exit 1; }
    printf 'Smoke OK: /voice/healthz=200, unauth=/voice/v1/chat/completions=401, hmac_secret_sha256=%s\n' "$hmac_sha256"
    printf 'Sync DOSO_VOICE_TOKEN_SIGNING_SECRET from %s into Supabase Edge Function voice-token secrets.\n' "$env_file"
else
    printf 'Configured %s (hmac_secret_sha256=%s); service remains stopped.\n' "$env_file" "$hmac_sha256"
fi
