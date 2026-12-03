#!/usr/bin/env bash
set -euo pipefail

# Factory / fleet Ed25519 identity enrollment & revocation CLI for doso-voice.
# Writes to Supabase private.voice_device_identities and optionally revokes active
# signed tokens immediately in /etc/doso/robot-cloud/voice-gateway/devices.json.
#
# Usage (run as root on 47.103.89.137):
#   enroll-voice-device.sh enroll --device-id UUID --pubkey-file /path/to/pub.pem \
#       [--label thunder-004] [--ring canary|prod] [--hw rdk-s100p] [--rpm 60]
#   enroll-voice-device.sh revoke --device-id UUID
#   enroll-voice-device.sh enable --device-id UUID
#   enroll-voice-device.sh list

test "$(id -u)" -eq 0 || { echo "Must run as root" >&2; exit 1; }

cmd="${1:-list}"
shift || true

DEVICE_ID=""
PUBKEY_FILE=""
LABEL=""
RING="prod"
HW=""
RPM="60"
DAILY_TOKENS="500000"
DAILY_AUDIO_SEC="14400"
GW_DEVICES_FILE="/etc/doso/robot-cloud/voice-gateway/devices.json"

while [ $# -gt 0 ]; do
    case "$1" in
        --device-id) DEVICE_ID="${2:-}"; shift 2 ;;
        --pubkey-file) PUBKEY_FILE="${2:-}"; shift 2 ;;
        --label) LABEL="${2:-}"; shift 2 ;;
        --ring) RING="${2:-}"; shift 2 ;;
        --hw) HW="${2:-}"; shift 2 ;;
        --rpm) RPM="${2:-}"; shift 2 ;;
        --daily-tokens) DAILY_TOKENS="${2:-}"; shift 2 ;;
        --daily-audio-sec) DAILY_AUDIO_SEC="${2:-}"; shift 2 ;;
        *) echo "Unknown arg: $1" >&2; exit 2 ;;
    esac
done

update_gateway_killswitch() {
    local did="$1"
    local mode="$2" # "revoke" or "clear"
    python3 - "$GW_DEVICES_FILE" "$did" "$mode" <<'PY'
import json, pathlib, sys

path = pathlib.Path(sys.argv[1])
did, mode = sys.argv[2], sys.argv[3]
data = json.loads(path.read_text(encoding="utf-8")) if path.is_file() else {"devices": {}}
devices = data.setdefault("devices", {})
if mode == "revoke":
    entry = devices.get(did) or {}
    entry["enabled"] = False
    entry.setdefault("token", "")
    devices[did] = entry
elif mode == "clear":
    if did in devices and not devices[did].get("token"):
        del devices[did]
    elif did in devices:
        devices[did]["enabled"] = True
tmp = path.with_suffix(".json.tmp")
tmp.write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
tmp.replace(path)
PY
    chown root:doso-cloud "$GW_DEVICES_FILE"
    chmod 640 "$GW_DEVICES_FILE"
}

case "$cmd" in
    enroll)
        test -n "$DEVICE_ID" || { echo "--device-id required" >&2; exit 2; }
        test -f "$PUBKEY_FILE" || { echo "--pubkey-file missing: $PUBKEY_FILE" >&2; exit 2; }
        openssl pkey -pubin -in "$PUBKEY_FILE" -noout >/dev/null
        PUBKEY_PEM="$(cat "$PUBKEY_FILE")"
        docker exec -i supabase-db psql -U postgres -d postgres -v ON_ERROR_STOP=1 \
            -v did="$DEVICE_ID" -v lbl="$LABEL" -v rng="$RING" -v hw="$HW" \
            -v pk="$PUBKEY_PEM" -v rpm="$RPM" -v dt="$DAILY_TOKENS" -v da="$DAILY_AUDIO_SEC" <<'SQL'
INSERT INTO private.voice_device_identities (
  device_id, label, ring, hardware_revision, public_key_pem, enabled, rpm, daily_token_limit, daily_audio_sec_limit, allow_realtime
) VALUES (
  :'did', :'lbl', :'rng', :'hw', :'pk', true, :'rpm'::int, :'dt'::int, :'da'::int, true
)
ON CONFLICT (device_id) DO UPDATE SET
  label = EXCLUDED.label,
  ring = EXCLUDED.ring,
  hardware_revision = EXCLUDED.hardware_revision,
  public_key_pem = EXCLUDED.public_key_pem,
  enabled = true,
  rpm = EXCLUDED.rpm,
  daily_token_limit = EXCLUDED.daily_token_limit,
  daily_audio_sec_limit = EXCLUDED.daily_audio_sec_limit,
  updated_at = now();
SQL
        update_gateway_killswitch "$DEVICE_ID" clear
        echo "ENROLLED device_id=$DEVICE_ID label=$LABEL ring=$RING"
        ;;
    revoke)
        test -n "$DEVICE_ID" || { echo "--device-id required" >&2; exit 2; }
        docker exec -i supabase-db psql -U postgres -d postgres -v ON_ERROR_STOP=1 -v did="$DEVICE_ID" <<'SQL'
UPDATE private.voice_device_identities SET enabled = false, updated_at = now() WHERE device_id = :'did';
SQL
        update_gateway_killswitch "$DEVICE_ID" revoke
        echo "REVOKED device_id=$DEVICE_ID (issuer disabled + gateway hot kill-switch active in <=2s)"
        ;;
    enable)
        test -n "$DEVICE_ID" || { echo "--device-id required" >&2; exit 2; }
        docker exec -i supabase-db psql -U postgres -d postgres -v ON_ERROR_STOP=1 -v did="$DEVICE_ID" <<'SQL'
UPDATE private.voice_device_identities SET enabled = true, updated_at = now() WHERE device_id = :'did';
SQL
        update_gateway_killswitch "$DEVICE_ID" clear
        echo "ENABLED device_id=$DEVICE_ID"
        ;;
    list)
        docker exec supabase-db psql -U postgres -d postgres -c \
            "SELECT device_id, label, ring, hardware_revision, enabled, rpm, daily_token_limit, updated_at FROM private.voice_device_identities ORDER BY updated_at DESC;"
        ;;
    *)
        echo "Usage: $0 {enroll|revoke|enable|list}" >&2
        exit 2
        ;;
esac
