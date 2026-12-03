#!/usr/bin/env bash
set -euo pipefail

# Install the DOSO Voice AI Gateway x86_64 package on Shanghai ECS
# without starting it before secrets are configured.
test "$(id -u)" -eq 0

package_dir="${1:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../../artifacts/robot-cloud/releases/doso-voice-gateway-x86_64" 2>/dev/null && pwd || true)}"
test -n "$package_dir" || { printf 'usage: %s <package-dir>\n' "$0" >&2; exit 2; }
package_dir="$(cd "$package_dir" && pwd)"

binary="$package_dir/doso-voice-gateway"
service="$package_dir/doso-voice-gateway.service"
checksum="$package_dir/doso-voice-gateway.sha256"

test -f "$binary"
test -f "$service"
test -f "$checksum"

expected_sha256="$(awk 'NF { print $1; exit }' "$checksum" | tr -d '\r\n')"
actual_sha256="$(sha256sum "$binary" | awk '{ print $1 }')"
test "${expected_sha256,,}" = "${actual_sha256,,}" || {
    printf 'SHA-256 mismatch: expected %s got %s\n' "$expected_sha256" "$actual_sha256" >&2
    exit 1
}

if ! id doso-cloud >/dev/null 2>&1; then
    useradd --system --home-dir /var/lib/doso-voice-gateway --shell /usr/sbin/nologin doso-cloud
fi

install -d -o doso-cloud -g doso-cloud -m 750 /var/lib/doso-voice-gateway
install -d -o root -g doso-cloud -m 750 /etc/doso/robot-cloud/voice-gateway
install -d -o root -g root -m 755 /opt/doso/bin

# Atomic binary swap so upgrades preserve rollback copy
if test -f /opt/doso/bin/doso-voice-gateway; then
    cp -a /opt/doso/bin/doso-voice-gateway /opt/doso/bin/doso-voice-gateway.prev
fi
install -o root -g root -m 755 "$binary" /opt/doso/bin/doso-voice-gateway.new
mv -f /opt/doso/bin/doso-voice-gateway.new /opt/doso/bin/doso-voice-gateway

install -o root -g root -m 644 "$service" /etc/systemd/system/doso-voice-gateway.service
if test -f "$package_dir/env.example"; then
    install -o root -g doso-cloud -m 640 "$package_dir/env.example" /etc/doso/robot-cloud/voice-gateway/voice-gateway.env.example
fi
if test -f "$package_dir/nginx-voice-gateway.conf"; then
    install -o root -g root -m 644 "$package_dir/nginx-voice-gateway.conf" /etc/doso/robot-cloud/voice-gateway/nginx-voice-gateway.conf
fi

if test ! -e /etc/doso/robot-cloud/voice-gateway/devices.json; then
    printf '{"devices":{}}\n' > /etc/doso/robot-cloud/voice-gateway/devices.json
fi
chown root:doso-cloud /etc/doso/robot-cloud/voice-gateway/devices.json
chmod 640 /etc/doso/robot-cloud/voice-gateway/devices.json

if test ! -e /etc/doso/robot-cloud/voice-gateway/remote-config.json; then
    if test -f "$package_dir/remote-config.example.json"; then
        cp "$package_dir/remote-config.example.json" /etc/doso/robot-cloud/voice-gateway/remote-config.json
    else
        printf '{"version":"initial","global":{},"devices":{}}\n' > /etc/doso/robot-cloud/voice-gateway/remote-config.json
    fi
fi
chown root:doso-cloud /etc/doso/robot-cloud/voice-gateway/remote-config.json
chmod 640 /etc/doso/robot-cloud/voice-gateway/remote-config.json

systemctl daemon-reload
systemd-analyze verify /etc/systemd/system/doso-voice-gateway.service
printf 'Installed doso-voice-gateway (sha256=%s); run configure-voice-gateway.sh [--start] next.\n' "$actual_sha256"
