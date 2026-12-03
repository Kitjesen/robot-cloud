#!/usr/bin/env python3
"""Zero-touch factory provisioning, cloud enrollment, and QC verification CLI for DOSO robots.

Pure Python 3 standard library + `openssl` CLI (no third-party pip dependencies).
Supports RDK S100P (`rdk-s100p`) and RK3588 (`rk3588`) production boards.

Modes:
  --mode robot         Idempotent on-robot provisioning (supports --root <dir> for isolated tests)
  --mode cloud-enroll  Consume public enrollment bundle -> register in OTA Release, Voice DB SQL/API, Voice Gateway
  --mode verify        Read-only factory QC gate verifying all 8 production readiness invariants
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
import uuid
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

ALLOWED_BOARDS = ("rdk-s100p", "rk3588")
ALLOWED_RINGS = ("dev", "canary", "prod")
ALLOWED_ARCHS = ("aarch64", "x86_64")
ALLOWED_SLOT_BACKENDS = ("userspace-only", "rauc", "uboot-ab")

BOARD_PROFILE_FIELDS = frozenset(
    {
        "boardId",
        "soc",
        "arch",
        "hardwareRevision",
        "compatibleHardwareRevisions",
        "canInterface",
        "audioDevice",
        "systemSlotBackend",
        "notes",
    }
)

BOARD_RT_CPUS: dict[str, str] = {
    "rdk-s100p": "4,5",
    "rk3588": "6,7",
}

DEVICE_ID_RE = re.compile(r"^[A-Za-z0-9._-]{1,128}$")
TENANT_ID_RE = re.compile(r"^[A-Za-z0-9._-]{1,64}$")
LABEL_RE = re.compile(r"^[A-Za-z0-9._:/ -]{1,128}$")
SEMVER_RE = re.compile(r"^v?[0-9]+\.[0-9]+\.[0-9]+(?:-[A-Za-z0-9.-]+)?$")

FORBIDDEN_VENDOR_ENV_KEYS = frozenset(
    {
        "DASHSCOPE_API_KEY",
        "HUOSHAN_ACCESS_TOKEN",
        "HUOSHAN_APP_ID",
        "VOLC_ASR_API_KEY",
        "VOLC_TTS_ACCESS_TOKEN",
        "MOONSHOT_API_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "DEEPSEEK_API_KEY",
        "DOSO_VOICE_REALTIME_API_KEY",
        "DOSO_VOICE_GATEWAY_TOKEN",
        "DOSO_DEVICE_TOKEN",
    }
)

FORBIDDEN_VALUE_PREFIXES = (
    "sk-",
    "sk_",
)

DEFAULT_GATEWAY_URL = "https://api.dosorobotics.com"
DEFAULT_MODEL = "THUNDER 01"
DEFAULT_BOOTLOADER_VERSION = "1.0.0"
DEFAULT_BRAINSTEM_VERSION = "0.0.12"
DEFAULT_BRAINSTEM_RELEASE = "v0.0.12"
DEFAULT_OTA_VERIFY_KEY = "/etc/doso/ota-release-signing.pub.pem"
DEFAULT_POLL_INTERVAL_SECS = 15

TRUTHY_VALUES = frozenset({"1", "true", "yes", "on"})


class ProvisionError(ValueError):
    """Actionable provisioning or validation error (never contains secrets)."""


def utc_now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def default_board_profiles_dir() -> Path:
    return Path(__file__).resolve().parents[2] / "board-profiles"


def normalize_root(raw_root: str | Path) -> Path:
    return Path(raw_root).resolve()


def root_path(root: Path, posix_abs_path: str) -> Path:
    """Resolve an absolute robot POSIX path (e.g. '/etc/doso/ota.env') under `root`."""
    clean = posix_abs_path.strip()
    if not clean.startswith("/"):
        raise ProvisionError(f"expected absolute POSIX path, got: {posix_abs_path!r}")
    parts = [p for p in clean.lstrip("/").split("/") if p not in ("", ".")]
    if any(p == ".." for p in parts):
        raise ProvisionError(f"path traversal rejected: {posix_abs_path!r}")
    if str(root) == "/" and os.name == "posix":
        return Path("/" + "/".join(parts))
    return root.joinpath(*parts)


def is_truthy(value: str | None) -> bool:
    return (value or "").strip().lower() in TRUTHY_VALUES


def validate_device_id(value: str) -> str:
    cleaned = (value or "").strip()
    if not cleaned or ".." in cleaned or "/" in cleaned or "\\" in cleaned:
        raise ProvisionError(f"invalid device_id: {value!r}")
    if not DEVICE_ID_RE.fullmatch(cleaned):
        raise ProvisionError(f"device_id must match [A-Za-z0-9._-] (1..128 chars): {value!r}")
    return cleaned


def validate_ring(value: str) -> str:
    cleaned = (value or "").strip().lower()
    if cleaned not in ALLOWED_RINGS:
        raise ProvisionError(f"ring must be one of {ALLOWED_RINGS}, got {value!r}")
    return cleaned


def validate_tenant_id(value: str | None) -> str:
    cleaned = (value or "").strip()
    if not cleaned:
        return ""
    if not TENANT_ID_RE.fullmatch(cleaned):
        raise ProvisionError(f"tenant_id must match [A-Za-z0-9._-] (1..64 chars): {value!r}")
    return cleaned


def validate_label(value: str | None) -> str:
    cleaned = (value or "").strip()
    if not cleaned:
        return ""
    if "\n" in cleaned or "\r" in cleaned or not LABEL_RE.fullmatch(cleaned):
        raise ProvisionError(f"invalid label: {value!r}")
    return cleaned


def validate_semver(value: str, field_name: str) -> str:
    cleaned = (value or "").strip()
    if not SEMVER_RE.fullmatch(cleaned):
        raise ProvisionError(f"{field_name} must be valid SemVer (e.g. 0.0.12 or v0.0.12): {value!r}")
    return cleaned


def validate_http_url(url: str, field_name: str, *, allow_http: bool = True) -> str:
    cleaned = (url or "").strip().rstrip("/")
    parsed = urllib.parse.urlparse(cleaned)
    allowed_schemes = ("https", "http") if allow_http else ("https",)
    if parsed.scheme not in allowed_schemes or not parsed.netloc:
        raise ProvisionError(
            f"{field_name} must be a valid {'/'.join(allowed_schemes)} URL: {url!r}"
        )
    if any(ch in cleaned for ch in ("\r", "\n", "\0")):
        raise ProvisionError(f"{field_name} contains illegal control characters")
    return cleaned


def validate_board_profile(data: Any, *, strict_keys: bool = False) -> dict[str, Any]:
    if not isinstance(data, dict):
        raise ProvisionError("board profile must be a JSON object")

    missing = sorted(BOARD_PROFILE_FIELDS - set(data.keys()))
    if missing:
        raise ProvisionError(f"board profile missing required fields: {', '.join(missing)}")
    if strict_keys:
        extra = sorted(set(data.keys()) - BOARD_PROFILE_FIELDS)
        if extra:
            raise ProvisionError(f"board profile contains unexpected fields: {', '.join(extra)}")

    for req_str in ("boardId", "soc", "arch", "hardwareRevision"):
        val = data.get(req_str)
        if not isinstance(val, str) or not val.strip():
            raise ProvisionError(f"board profile field '{req_str}' must be a non-empty string")

    arch = data["arch"].strip()
    if arch not in ALLOWED_ARCHS:
        raise ProvisionError(f"board profile arch must be one of {ALLOWED_ARCHS}, got {arch!r}")

    compat = data.get("compatibleHardwareRevisions")
    if (
        not isinstance(compat, list)
        or not compat
        or not all(isinstance(item, str) and item.strip() for item in compat)
    ):
        raise ProvisionError("board profile 'compatibleHardwareRevisions' must be a non-empty string array")

    hw_rev = data["hardwareRevision"].strip()
    compat_norm = [item.strip() for item in compat]
    if hw_rev not in compat_norm:
        raise ProvisionError(
            f"board profile compatibleHardwareRevisions must include hardwareRevision {hw_rev!r}"
        )
    if arch == "aarch64" and "arm64-universal" not in compat_norm:
        raise ProvisionError(
            "aarch64 board profile compatibleHardwareRevisions must include 'arm64-universal'"
        )

    for opt_str in ("canInterface", "audioDevice", "notes"):
        val = data.get(opt_str)
        if not isinstance(val, str):
            raise ProvisionError(f"board profile field '{opt_str}' must be a string")

    backend = data.get("systemSlotBackend")
    if not isinstance(backend, str) or backend.strip() not in ALLOWED_SLOT_BACKENDS:
        raise ProvisionError(
            f"board profile systemSlotBackend must be one of {ALLOWED_SLOT_BACKENDS}, got {backend!r}"
        )

    return {
        "boardId": data["boardId"].strip(),
        "soc": data["soc"].strip(),
        "arch": arch,
        "hardwareRevision": hw_rev,
        "compatibleHardwareRevisions": compat_norm,
        "canInterface": data["canInterface"].strip(),
        "audioDevice": data["audioDevice"].strip(),
        "systemSlotBackend": backend.strip(),
        "notes": data["notes"].strip(),
    }


def load_board_profile_file(path: Path, *, strict_keys: bool = False) -> dict[str, Any]:
    if not path.is_file():
        raise ProvisionError(f"board profile not found: {path}")
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise ProvisionError(f"invalid board profile JSON ({path}): {exc}") from exc
    return validate_board_profile(raw, strict_keys=strict_keys)


def resolve_board_profile_source(
    board: str | None,
    board_profile_src: Path | None,
    board_profiles_dir: Path | None,
) -> Path:
    if board_profile_src is not None:
        return board_profile_src
    if not board:
        raise ProvisionError("either --board or --board-profile-src is required")
    clean_board = board.strip().lower()
    if clean_board not in ALLOWED_BOARDS:
        raise ProvisionError(f"--board must be one of {ALLOWED_BOARDS}, got {board!r}")
    base_dir = board_profiles_dir or default_board_profiles_dir()
    return base_dir / f"{clean_board}.json"


def set_posix_mode(path: Path, mode: int) -> None:
    if os.name == "posix":
        os.chmod(path, mode)


def atomic_write_bytes(path: Path, data: bytes, *, posix_mode: int = 0o644) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent))
    tmp_path = Path(tmp_name)
    try:
        if os.name == "posix":
            os.fchmod(fd, min(posix_mode, 0o600))
        with os.fdopen(fd, "wb") as fh:
            fh.write(data)
            fh.flush()
            os.fsync(fh.fileno())
        set_posix_mode(tmp_path, posix_mode)
        os.replace(tmp_path, path)
    finally:
        if tmp_path.exists():
            tmp_path.unlink(missing_ok=True)


def atomic_write_text_lf(path: Path, text: str, *, posix_mode: int = 0o644) -> None:
    normalized = text.replace("\r\n", "\n").replace("\r", "\n")
    if not normalized.endswith("\n"):
        normalized += "\n"
    atomic_write_bytes(path, normalized.encode("utf-8"), posix_mode=posix_mode)


def find_openssl() -> str:
    binary = shutil.which("openssl")
    if not binary:
        raise ProvisionError("openssl CLI not found on PATH")
    return binary


def run_openssl(args: list[str], *, input_bytes: bytes | None = None) -> bytes:
    openssl_bin = find_openssl()
    proc = subprocess.run(
        [openssl_bin, *args],
        input=input_bytes,
        capture_output=True,
        check=False,
        timeout=15,
    )
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        # Redact any accidental PEM blocks in stderr just in case.
        if "PRIVATE KEY" in err:
            err = "openssl failed (stderr redacted)"
        raise ProvisionError(f"openssl {' '.join(args[:2])} failed (rc={proc.returncode}): {err}")
    return proc.stdout


def normalize_pem_bytes(raw: bytes) -> bytes:
    text = raw.decode("utf-8", errors="strict").replace("\r\n", "\n").replace("\r", "\n").strip() + "\n"
    return text.encode("utf-8")


def validate_ed25519_public_pem_bytes(pub_bytes: bytes) -> bytes:
    normalized = normalize_pem_bytes(pub_bytes)
    if b"PRIVATE KEY" in normalized:
        raise ProvisionError("public key input unexpectedly contains a PRIVATE KEY block")
    if b"-----BEGIN PUBLIC KEY-----" not in normalized or b"-----END PUBLIC KEY-----" not in normalized:
        raise ProvisionError("public key must be PEM SubjectPublicKeyInfo (BEGIN/END PUBLIC KEY)")
    text_out = run_openssl(["pkey", "-pubin", "-text", "-noout"], input_bytes=normalized).decode(
        "utf-8", errors="replace"
    )
    if "ed25519" not in text_out.lower():
        raise ProvisionError("public key is not an Ed25519 key")
    return normalized


def derive_ed25519_public_from_private(priv_path: Path) -> bytes:
    if not priv_path.is_file():
        raise ProvisionError(f"private key file missing: {priv_path}")
    raw = priv_path.read_bytes()
    if b"-----BEGIN PRIVATE KEY-----" not in raw or b"-----END PRIVATE KEY-----" not in raw:
        raise ProvisionError(f"private key is not PKCS#8 PEM: {priv_path}")
    text_out = run_openssl(["pkey", "-in", str(priv_path), "-text", "-noout"]).decode(
        "utf-8", errors="replace"
    )
    if "ed25519" not in text_out.lower():
        raise ProvisionError(f"private key is not Ed25519: {priv_path}")
    pub_raw = run_openssl(["pkey", "-in", str(priv_path), "-pubout"])
    return validate_ed25519_public_pem_bytes(pub_raw)


def verify_ed25519_keypair(priv_path: Path, pub_path: Path) -> tuple[bool, str]:
    if not priv_path.is_file():
        return False, f"private key missing: {priv_path}"
    if not pub_path.is_file():
        return False, f"public key missing: {pub_path}"
    try:
        derived_pub = derive_ed25519_public_from_private(priv_path)
        stored_pub = validate_ed25519_public_pem_bytes(pub_path.read_bytes())
    except (OSError, ProvisionError, UnicodeDecodeError) as exc:
        return False, str(exc)
    if derived_pub != stored_pub:
        return False, f"public key does not match private key: {pub_path}"
    if os.name == "posix":
        mode = stat.S_IMODE(priv_path.stat().st_mode)
        if mode & 0o007:
            return False, f"private key is world-accessible (mode {oct(mode)}): {priv_path}"
        if mode & 0o020:
            return False, f"private key is group-writable (mode {oct(mode)}): {priv_path}"
    return True, f"ed25519 keypair valid (pub_sha256={hashlib.sha256(stored_pub).hexdigest()[:16]})"


def ensure_ed25519_keypair(
    priv_path: Path,
    pub_path: Path,
    *,
    rotate: bool = False,
) -> tuple[str, bytes]:
    """Ensure Ed25519 keypair exists. Never overwrites existing keys unless rotate=True."""
    if not rotate and priv_path.is_file():
        derived_pub = derive_ed25519_public_from_private(priv_path)
        if pub_path.is_file():
            stored_pub = validate_ed25519_public_pem_bytes(pub_path.read_bytes())
            if derived_pub != stored_pub:
                raise ProvisionError(
                    f"existing keypair mismatch between {priv_path} and {pub_path}; pass --rotate-keys to regenerate"
                )
            set_posix_mode(priv_path, 0o640)
            set_posix_mode(pub_path, 0o644)
            return "preserved", stored_pub
        atomic_write_bytes(pub_path, derived_pub, posix_mode=0o644)
        set_posix_mode(priv_path, 0o640)
        return "preserved_derived_pub", derived_pub

    priv_path.parent.mkdir(parents=True, exist_ok=True)
    pub_path.parent.mkdir(parents=True, exist_ok=True)
    action = "rotated" if (rotate and priv_path.is_file()) else "created"

    with tempfile.TemporaryDirectory(prefix="doso-keygen-") as tmpdir:
        tmp_priv = Path(tmpdir) / "key.pem"
        tmp_pub = Path(tmpdir) / "pub.pem"
        run_openssl(["genpkey", "-algorithm", "ED25519", "-out", str(tmp_priv)])
        set_posix_mode(tmp_priv, 0o600)
        run_openssl(["pkey", "-in", str(tmp_priv), "-pubout", "-out", str(tmp_pub)])
        priv_bytes = normalize_pem_bytes(tmp_priv.read_bytes())
        pub_bytes = validate_ed25519_public_pem_bytes(tmp_pub.read_bytes())

    atomic_write_bytes(priv_path, priv_bytes, posix_mode=0o640)
    atomic_write_bytes(pub_path, pub_bytes, posix_mode=0o644)
    return action, pub_bytes


def parse_env_file(path: Path) -> dict[str, str]:
    if not path.is_file():
        return {}
    result: dict[str, str] = {}
    for raw_line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, val = line.split("=", 1)
        key = key.strip()
        val = val.strip()
        if len(val) >= 2 and val[0] == val[-1] and val[0] in ("'", '"'):
            val = val[1:-1]
        if key:
            result[key] = val
    return result


def is_loopback_listen(addr: str) -> bool:
    cleaned = (addr or "").strip().lower()
    if not cleaned:
        return False
    if cleaned.startswith("127.0.0.1:"):
        port_s = cleaned.split(":", 1)[1]
        return port_s.isdigit() and 1 <= int(port_s) <= 65535
    if cleaned.startswith("[::1]:"):
        port_s = cleaned.split("]:", 1)[1]
        return port_s.isdigit() and 1 <= int(port_s) <= 65535
    if cleaned.startswith("localhost:"):
        port_s = cleaned.split(":", 1)[1]
        return port_s.isdigit() and 1 <= int(port_s) <= 65535
    return False


def render_ota_env(
    *,
    device_id: str,
    model: str,
    profile: dict[str, Any],
    ring: str,
    tenant_id: str,
    bootloader_version: str,
    brainstem_version: str,
    brainstem_release: str,
    ota_verify_key: str,
    ota_cloud_url: str,
    poll_interval_secs: int,
) -> str:
    lines = [
        "# Managed by doso-provision.py (zero vendor API keys; signed health proof + hardware safety gates)",
        f"DOSO_DEVICE_ID={device_id}",
        f"DOSO_MODEL={model}",
        f"DOSO_HARDWARE_REVISION={profile['hardwareRevision']}",
        "DOSO_BOARD_PROFILE=/etc/doso/board-profile.json",
        f"DOSO_OTA_RING={ring}",
        f"DOSO_TENANT_ID={tenant_id}",
        f"DOSO_BOOTLOADER_VERSION={bootloader_version}",
        f"DOSO_BRAINSTEM_VERSION={brainstem_version}",
        f"DOSO_BRAINSTEM_RELEASE={brainstem_release}",
        "DOSO_BATTERY_PERCENT=100",
        "DOSO_DEVICE_ONLINE=true",
        "DOSO_TASK_RUNNING=false",
        "",
        "DOSO_OTA_ROOT=/var/lib/doso-ota",
        "DOSO_OTA_STAGING_DIR=/ota/staging",
        "DOSO_OTA_RELEASES_DIR=/opt/doso/releases",
        "DOSO_OTA_CURRENT_LINK=/opt/doso/current",
        "DOSO_OTA_LAST_GOOD_LINK=/opt/doso/last-known-good",
        "DOSO_OTA_COMPONENTS_ROOT=/opt/doso/components",
        "DOSO_OTA_KEEP_HISTORY=2",
        "DOSO_OTA_UNIT=doso-ota.service",
        "DOSO_BRAINSTEM_UNIT=doso-brainstem.service",
        "DOSO_OTA_BIND=127.0.0.1:13147",
        "DOSO_OTA_LAN_SIGNED_ONLY=true",
        f"DOSO_OTA_VERIFY_KEY={ota_verify_key}",
        "",
        "DOSO_OTA_BOOT_ID=/run/doso/brainstem.boot_id",
        "DOSO_OTA_BRAINSTEM_HEALTH_URL=http://127.0.0.1:5054/health",
        "DOSO_OTA_HEALTH_VERIFY_KEY=/etc/doso/health-signing.pub.pem",
        "DOSO_OTA_REQUIRE_CAN_READ_ONLY=false",
        "DOSO_OTA_REQUIRE_ALL_MOTORS_ONLINE=1",
        "DOSO_OTA_REQUIRE_IMU_FRESH=1",
        "DOSO_OTA_MIN_VBUS_V=44.0",
        "",
        "DOSO_POLICY_ADMIN_URL=http://127.0.0.1:5054",
        f"DOSO_OTA_CLOUD_URL={ota_cloud_url}",
        f"DOSO_OTA_POLL_INTERVAL_SECS={poll_interval_secs}",
        "",
    ]
    return "\n".join(lines)


def render_brainstem_env(
    *,
    device_id: str,
    profile: dict[str, Any],
    brainstem_release: str,
) -> str:
    rt_cpus = BOARD_RT_CPUS.get(profile["boardId"], "2,3")
    can_iface = profile["canInterface"] or "can0"
    lines = [
        "# Managed by doso-provision.py (zero vendor API keys; loopback :5054 + Ed25519 /health signing)",
        f"DOSO_DEVICE_ID={device_id}",
        "DOSO_BOARD_PROFILE=/etc/doso/board-profile.json",
        f"DOSO_HARDWARE_REVISION={profile['hardwareRevision']}",
        "DOSO_HAL_BACKEND=socketcan",
        f"DOSO_CAN_INTERFACE={can_iface}",
        "DOSO_PACKAGES_DIR=/opt/doso/data/models/packages",
        "DOSO_GESTURES_DIR=/opt/doso/data/gestures",
        "ONNXRUNTIME_DLL_PATH=/usr/lib/aarch64-linux-gnu/libonnxruntime.so",
        "LD_LIBRARY_PATH=/opt/doso/current/lib:/usr/lib/aarch64-linux-gnu:/usr/local/lib",
        "DOSO_IMU_PORT=/dev/imu",
        "DOSO_REMOTE_PORT=/dev/yunzhuo",
        "ASKME_ENDPOINT=http://127.0.0.1:8770",
        "THUNDER_ALLOW_MOTOR_ENABLE=false",
        "",
        "DOSO_ZENOH_LISTEN=tcp/0.0.0.0:7447",
        f"DOSO_ZENOH_PREFIX=doso/{device_id}",
        "DOSO_ZENOH_SCOUTING=false",
        "DOSO_ZENOH_SHM=false",
        f"DOSO_RT_CPUS={rt_cpus}",
        "BRAINSTEM_BASE_GATEWAY_LISTEN=0.0.0.0:5052",
        "DOSO_BRAINSTEM_LISTEN=off",
        "DOSO_LOCAL_STATUS_LISTEN=127.0.0.1:13146",
        "DOSO_POLICY_ADMIN_LISTEN=127.0.0.1:5054",
        "DOSO_HEALTH_SIGNING_KEY=/etc/doso/health-signing.key.pem",
        f"DOSO_FIRMWARE_VERSION={brainstem_release}",
        "DOSO_SHM_IPC_ENABLED=true",
        "DOSO_SHM_PROPRIO_NAME=/doso_proprio_v1",
        "DOSO_SHM_CMD_NAME=/doso_ext_cmd_v1",
        "RUST_LOG=info",
        "",
    ]
    return "\n".join(lines)


def render_voice_env(
    *,
    device_id: str,
    profile: dict[str, Any],
    ring: str,
    tenant_id: str,
    voice_gateway_url: str,
    voice_token_url: str,
) -> str:
    audio_dev = profile["audioDevice"] or "usb-esp32-audio"
    lines = [
        "# Managed by doso-provision.py (ZERO vendor API keys; Ed25519 challenge-exchange via LoadCredential)",
        "# IMPORTANT: Do NOT set DOSO_VOICE_VERSION here; :8770/api/status resolves version from release.json.",
        "DOSO_CLOUD_MODE=gateway",
        f"DOSO_DEVICE_ID={device_id}",
        "DOSO_BOARD_PROFILE=/etc/doso/board-profile.json",
        f"DOSO_HARDWARE_REVISION={profile['hardwareRevision']}",
        f"DOSO_OTA_RING={ring}",
        f"DOSO_TENANT_ID={tenant_id}",
        f"DOSO_AUDIO_DEVICE={audio_dev}",
        f"DOSO_VOICE_GATEWAY_URL={voice_gateway_url}",
        f"DOSO_VOICE_TOKEN_URL={voice_token_url}",
        "# Mount /etc/doso/device-identity.key.pem via systemd LoadCredential=device-signing.key:/etc/doso/device-identity.key.pem",
        "",
    ]
    return "\n".join(lines)


def derive_gateway_endpoints(
    gateway_url: str,
    ota_url: str | None,
    voice_gateway_url: str | None,
    voice_token_url: str | None,
    *,
    allow_http: bool = True,
) -> tuple[str, str, str, str]:
    gw = validate_http_url(gateway_url, "gateway_url", allow_http=allow_http)
    resolved_ota = (
        validate_http_url(ota_url, "ota_url", allow_http=allow_http)
        if ota_url
        else f"{gw}/ota"
    )
    resolved_voice_gw = (
        validate_http_url(voice_gateway_url, "voice_gateway_url", allow_http=allow_http)
        if voice_gateway_url
        else f"{gw}/voice"
    )
    resolved_voice_tok = (
        validate_http_url(voice_token_url, "voice_token_url", allow_http=allow_http)
        if voice_token_url
        else f"{gw}/functions/v1/voice-token"
    )
    return gw, resolved_ota, resolved_voice_gw, resolved_voice_tok


def cmd_robot(args: argparse.Namespace) -> int:
    root = normalize_root(args.root)
    profile_src = resolve_board_profile_source(
        args.board, args.board_profile_src, args.board_profiles_dir
    )
    profile = load_board_profile_file(profile_src, strict_keys=False)

    ring = validate_ring(args.ring)
    tenant_id = validate_tenant_id(args.tenant_id)
    label = validate_label(args.label)
    model = (args.model or DEFAULT_MODEL).strip()
    if not model or "\n" in model or "\r" in model:
        raise ProvisionError("model must be a non-empty single-line string")
    bootloader_ver = validate_semver(args.bootloader_version, "bootloader_version")
    brainstem_ver = validate_semver(args.brainstem_version, "brainstem_version").lstrip("vV")
    brainstem_rel = validate_semver(args.brainstem_release, "brainstem_release")
    if args.poll_interval_secs < 5 or args.poll_interval_secs > 3600:
        raise ProvisionError("--poll-interval-secs must be between 5 and 3600")

    gw_url, ota_cloud_url, voice_gw_url, voice_tok_url = derive_gateway_endpoints(
        args.gateway_url,
        args.ota_url,
        args.voice_gateway_url,
        args.voice_token_url,
        allow_http=True,
    )

    etc_doso = root_path(root, "/etc/doso")
    etc_doso.mkdir(parents=True, exist_ok=True)

    ota_env_path = root_path(root, "/etc/doso/ota.env")
    if args.device_id:
        device_id = validate_device_id(args.device_id)
    else:
        existing_id = parse_env_file(ota_env_path).get("DOSO_DEVICE_ID", "").strip()
        device_id = validate_device_id(existing_id) if existing_id else str(uuid.uuid4())

    # 1. Install board-profile.json
    board_profile_dest = root_path(root, "/etc/doso/board-profile.json")
    atomic_write_text_lf(
        board_profile_dest,
        json.dumps(profile, indent=2, ensure_ascii=False),
        posix_mode=0o644,
    )

    # 2. Ensure Ed25519 keypairs (idempotent; never overwrites unless --rotate-keys)
    dev_priv = root_path(root, "/etc/doso/device-identity.key.pem")
    dev_pub = root_path(root, "/etc/doso/device-identity.pub.pem")
    health_priv = root_path(root, "/etc/doso/health-signing.key.pem")
    health_pub = root_path(root, "/etc/doso/health-signing.pub.pem")

    dev_key_action, dev_pub_bytes = ensure_ed25519_keypair(
        dev_priv, dev_pub, rotate=bool(args.rotate_keys)
    )
    health_key_action, health_pub_bytes = ensure_ed25519_keypair(
        health_priv, health_pub, rotate=bool(args.rotate_keys)
    )

    # Optional: install OTA release-signing public key if provided
    ota_verify_key_robot_path = args.ota_verify_key.strip() or DEFAULT_OTA_VERIFY_KEY
    if args.ota_verify_key_src is not None:
        src_bytes = validate_ed25519_public_pem_bytes(args.ota_verify_key_src.read_bytes())
        atomic_write_bytes(
            root_path(root, ota_verify_key_robot_path), src_bytes, posix_mode=0o644
        )

    # 3. Render env files cleanly (zero vendor keys)
    ota_env_text = render_ota_env(
        device_id=device_id,
        model=model,
        profile=profile,
        ring=ring,
        tenant_id=tenant_id,
        bootloader_version=bootloader_ver,
        brainstem_version=brainstem_ver,
        brainstem_release=brainstem_rel,
        ota_verify_key=ota_verify_key_robot_path,
        ota_cloud_url=ota_cloud_url,
        poll_interval_secs=args.poll_interval_secs,
    )
    brainstem_env_text = render_brainstem_env(
        device_id=device_id,
        profile=profile,
        brainstem_release=brainstem_rel,
    )
    voice_env_text = render_voice_env(
        device_id=device_id,
        profile=profile,
        ring=ring,
        tenant_id=tenant_id,
        voice_gateway_url=voice_gw_url,
        voice_token_url=voice_tok_url,
    )

    atomic_write_text_lf(ota_env_path, ota_env_text, posix_mode=0o640)
    atomic_write_text_lf(
        root_path(root, "/etc/doso/brainstem.env"), brainstem_env_text, posix_mode=0o640
    )
    atomic_write_text_lf(
        root_path(root, "/etc/doso/voice.env"), voice_env_text, posix_mode=0o640
    )

    tags = [profile["hardwareRevision"], f"board:{profile['boardId']}"]
    if tenant_id:
        tags.append(f"tenant:{tenant_id}")
    for extra_tag in args.tag or []:
        t = extra_tag.strip()
        if t and t not in tags:
            tags.append(t)

    bundle: dict[str, Any] = {
        "schemaVersion": 1,
        "generatedAt": utc_now_iso(),
        "deviceId": device_id,
        "label": label or f"{profile['boardId']}-{device_id[:8]}",
        "model": model,
        "boardId": profile["boardId"],
        "hardwareRevision": profile["hardwareRevision"],
        "compatibleHardwareRevisions": profile["compatibleHardwareRevisions"],
        "ring": ring,
        "tenantId": tenant_id,
        "tags": tags,
        "gatewayUrl": gw_url,
        "otaCloudUrl": ota_cloud_url,
        "voiceGatewayUrl": voice_gw_url,
        "voiceTokenUrl": voice_tok_url,
        "publicKeys": {
            "deviceIdentityPem": dev_pub_bytes.decode("utf-8"),
            "deviceIdentitySha256": hashlib.sha256(dev_pub_bytes).hexdigest(),
            "healthSigningPem": health_pub_bytes.decode("utf-8"),
            "healthSigningSha256": hashlib.sha256(health_pub_bytes).hexdigest(),
        },
        "keyAction": {
            "deviceIdentity": dev_key_action,
            "healthSigning": health_key_action,
        },
    }

    bundle_json = json.dumps(bundle, indent=2, ensure_ascii=False)
    if "PRIVATE KEY" in bundle_json:
        raise ProvisionError("safety abort: private key material detected in enrollment bundle")

    if args.bundle_out is not None:
        atomic_write_text_lf(args.bundle_out, bundle_json, posix_mode=0o644)

    summary = {
        "ok": True,
        "mode": "robot",
        "root": str(root),
        "deviceId": device_id,
        "boardId": profile["boardId"],
        "hardwareRevision": profile["hardwareRevision"],
        "ring": ring,
        "tenantId": tenant_id,
        "keyAction": bundle["keyAction"],
        "bundlePath": str(args.bundle_out) if args.bundle_out is not None else None,
        "publicKeySha256": {
            "deviceIdentity": bundle["publicKeys"]["deviceIdentitySha256"],
            "healthSigning": bundle["publicKeys"]["healthSigningSha256"],
        },
    }
    print(json.dumps(summary, indent=2, ensure_ascii=False))
    return 0


def sql_literal(value: str) -> str:
    if "\0" in value:
        raise ProvisionError("NUL byte rejected in SQL literal")
    return "'" + value.replace("'", "''") + "'"


def render_voice_identity_sql(
    *,
    device_id: str,
    label: str,
    ring: str,
    hardware_revision: str,
    public_key_pem: str,
    rpm: int,
    daily_tokens: int,
    daily_audio_sec: int,
) -> str:
    return (
        "INSERT INTO private.voice_device_identities (\n"
        "  device_id, label, ring, hardware_revision, public_key_pem, enabled, rpm, daily_token_limit, daily_audio_sec_limit, allow_realtime\n"
        ") VALUES (\n"
        f"  {sql_literal(device_id)}, {sql_literal(label)}, {sql_literal(ring)}, {sql_literal(hardware_revision)}, {sql_literal(public_key_pem)}, true, {int(rpm)}, {int(daily_tokens)}, {int(daily_audio_sec)}, true\n"
        ")\n"
        "ON CONFLICT (device_id) DO UPDATE SET\n"
        "  label = EXCLUDED.label,\n"
        "  ring = EXCLUDED.ring,\n"
        "  hardware_revision = EXCLUDED.hardware_revision,\n"
        "  public_key_pem = EXCLUDED.public_key_pem,\n"
        "  enabled = true,\n"
        "  rpm = EXCLUDED.rpm,\n"
        "  daily_token_limit = EXCLUDED.daily_token_limit,\n"
        "  daily_audio_sec_limit = EXCLUDED.daily_audio_sec_limit,\n"
        "  updated_at = now();\n"
    )


def build_voice_gateway_tenant_url(voice_gateway_url: str, device_id: str) -> str:
    base = voice_gateway_url.rstrip("/")
    encoded_id = urllib.parse.quote(device_id, safe="")
    if base.endswith("/voice"):
        return f"{base}/admin/v1/devices/{encoded_id}/tenant"
    return f"{base}/voice/admin/v1/devices/{encoded_id}/tenant"


def http_json_request(
    method: str,
    url: str,
    *,
    token: str | None = None,
    body: dict[str, Any] | None = None,
    timeout_s: int = 20,
) -> tuple[int, Any]:
    headers = {"Accept": "application/json"}
    data: bytes | None = None
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if body is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(body, ensure_ascii=False).encode("utf-8")
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    parsed_host = (urllib.parse.urlparse(url).hostname or "").lower()
    opener = (
        urllib.request.build_opener(urllib.request.ProxyHandler({}))
        if parsed_host in ("127.0.0.1", "localhost", "::1")
        else urllib.request.build_opener()
    )
    try:
        with opener.open(req, timeout=timeout_s) as resp:
            raw = resp.read()
            parsed = json.loads(raw.decode("utf-8")) if raw else None
            return int(resp.status), parsed
    except urllib.error.HTTPError as err:
        raw = err.read()
        try:
            detail = json.loads(raw.decode("utf-8")) if raw else {"status": err.code}
        except ValueError:
            detail = {"status": err.code, "body": raw.decode("utf-8", errors="replace")[:256]}
        raise ProvisionError(
            f"{method} {url} failed HTTP {err.code}: {json.dumps(detail, ensure_ascii=False)}"
        ) from err
    except urllib.error.URLError as err:
        raise ProvisionError(f"{method} {url} network error: {err.reason}") from err


def load_enrollment_bundle(path: Path) -> dict[str, Any]:
    if not path.is_file():
        raise ProvisionError(f"enrollment bundle not found: {path}")
    raw_text = path.read_text(encoding="utf-8")
    if "PRIVATE KEY" in raw_text:
        raise ProvisionError("refusing enrollment bundle containing PRIVATE KEY material")
    try:
        data = json.loads(raw_text)
    except json.JSONDecodeError as exc:
        raise ProvisionError(f"invalid enrollment bundle JSON: {exc}") from exc
    if not isinstance(data, dict):
        raise ProvisionError("enrollment bundle must be a JSON object")
    pub_keys = data.get("publicKeys")
    if not isinstance(pub_keys, dict) or not isinstance(pub_keys.get("deviceIdentityPem"), str):
        raise ProvisionError("enrollment bundle missing publicKeys.deviceIdentityPem")
    validate_ed25519_public_pem_bytes(pub_keys["deviceIdentityPem"].encode("utf-8"))
    if isinstance(pub_keys.get("healthSigningPem"), str) and pub_keys["healthSigningPem"].strip():
        validate_ed25519_public_pem_bytes(pub_keys["healthSigningPem"].encode("utf-8"))
    return data


def resolve_env_token(env_name: str, *, required: bool) -> str | None:
    val = (os.environ.get(env_name) or "").strip()
    if required and not val:
        raise ProvisionError(f"missing required environment variable {env_name}")
    return val or None


def cmd_cloud_enroll(args: argparse.Namespace) -> int:
    if args.bundle is None:
        raise ProvisionError("--bundle is required for --mode cloud-enroll")
    bundle = load_enrollment_bundle(args.bundle)

    device_id = validate_device_id(str(bundle.get("deviceId", "")))
    model = str(bundle.get("model") or DEFAULT_MODEL).strip()
    hw_rev = str(bundle.get("hardwareRevision") or "").strip()
    if not model or not hw_rev:
        raise ProvisionError("enrollment bundle missing model or hardwareRevision")

    ring = validate_ring(args.ring if args.ring is not None else str(bundle.get("ring") or "prod"))
    tenant_id = validate_tenant_id(
        args.tenant_id if args.tenant_id is not None else str(bundle.get("tenantId") or "")
    )
    label = validate_label(args.label if args.label is not None else str(bundle.get("label") or ""))
    if not label:
        label = f"{hw_rev}-{device_id[:8]}"

    raw_tags = bundle.get("tags") if isinstance(bundle.get("tags"), list) else []
    tags: list[str] = []
    for item in [hw_rev, *raw_tags, *(args.tag or [])]:
        if isinstance(item, str):
            t = item.strip()
            if t and t not in tags:
                tags.append(t)
    if tenant_id and f"tenant:{tenant_id}" not in tags:
        tags.append(f"tenant:{tenant_id}")

    ota_url = validate_http_url(
        args.ota_url or str(bundle.get("otaCloudUrl") or f"{DEFAULT_GATEWAY_URL}/ota"),
        "ota_url",
        allow_http=True,
    )
    voice_gw_url = validate_http_url(
        args.voice_gateway_url
        or str(bundle.get("voiceGatewayUrl") or f"{DEFAULT_GATEWAY_URL}/voice"),
        "voice_gateway_url",
        allow_http=True,
    )

    pub_pem_bytes = validate_ed25519_public_pem_bytes(
        bundle["publicKeys"]["deviceIdentityPem"].encode("utf-8")
    )
    pub_pem = pub_pem_bytes.decode("utf-8")

    dry_run = bool(args.dry_run)

    # 1. doso-ota-release device & ring registration (PUT /v1/devices/{device_id})
    ota_endpoint = f"{ota_url}/v1/devices/{urllib.parse.quote(device_id, safe='')}"
    ota_payload = {
        "model": model,
        "hardwareRevision": hw_rev,
        "enabled": True,
        "ring": ring,
        "tags": tags,
    }
    if dry_run:
        ota_result: dict[str, Any] = {
            "status": "dry_run",
            "method": "PUT",
            "url": ota_endpoint,
            "payload": ota_payload,
        }
    else:
        ota_token = resolve_env_token(args.ota_token_env, required=True)
        http_status, resp_body = http_json_request(
            "PUT", ota_endpoint, token=ota_token, body=ota_payload
        )
        ota_result = {
            "status": "enrolled",
            "httpStatus": http_status,
            "url": ota_endpoint,
            "response": resp_body,
        }

    # 2. Voice identity registry (idempotent SQL + optional admin API call)
    if args.rpm <= 0 or args.daily_tokens <= 0 or args.daily_audio_sec <= 0:
        raise ProvisionError("--rpm, --daily-tokens, and --daily-audio-sec must be positive")
    voice_sql = render_voice_identity_sql(
        device_id=device_id,
        label=label,
        ring=ring,
        hardware_revision=hw_rev,
        public_key_pem=pub_pem,
        rpm=args.rpm,
        daily_tokens=args.daily_tokens,
        daily_audio_sec=args.daily_audio_sec,
    )
    if args.sql_out is not None:
        atomic_write_text_lf(args.sql_out, voice_sql, posix_mode=0o644)

    voice_identity_result: dict[str, Any] = {
        "status": "sql_rendered",
        "table": "private.voice_device_identities",
        "publicKeySha256": hashlib.sha256(pub_pem_bytes).hexdigest(),
        "sqlOut": str(args.sql_out) if args.sql_out is not None else None,
        "sql": voice_sql,
    }
    if args.voice_identity_api_url:
        id_api_url = validate_http_url(
            args.voice_identity_api_url, "voice_identity_api_url", allow_http=True
        )
        id_api_payload = {
            "device_id": device_id,
            "label": label,
            "ring": ring,
            "hardware_revision": hw_rev,
            "public_key_pem": pub_pem,
            "enabled": True,
            "rpm": int(args.rpm),
            "daily_token_limit": int(args.daily_tokens),
            "daily_audio_sec_limit": int(args.daily_audio_sec),
            "allow_realtime": True,
        }
        if dry_run:
            voice_identity_result["apiCall"] = {
                "status": "dry_run",
                "method": "POST",
                "url": id_api_url,
                "payload": id_api_payload,
            }
        else:
            id_token = resolve_env_token(args.voice_identity_token_env, required=False)
            http_status, resp_body = http_json_request(
                "POST", id_api_url, token=id_token, body=id_api_payload
            )
            voice_identity_result["status"] = "enrolled_via_api"
            voice_identity_result["apiCall"] = {
                "status": "enrolled",
                "httpStatus": http_status,
                "url": id_api_url,
                "response": resp_body,
            }

    # 3. doso-voice-gateway tenant mapping (PUT /voice/admin/v1/devices/{device_id}/tenant)
    gw_tenant_url = build_voice_gateway_tenant_url(voice_gw_url, device_id)
    if args.skip_voice_gateway:
        voice_gw_result: dict[str, Any] = {"status": "skipped", "reason": "skip_voice_gateway"}
    elif not tenant_id and not args.clear_tenant:
        voice_gw_result = {
            "status": "skipped",
            "reason": "no_tenant_id_specified",
            "url": gw_tenant_url,
        }
    else:
        gw_payload = {"tenant_id": "" if args.clear_tenant else tenant_id}
        if dry_run:
            voice_gw_result = {
                "status": "dry_run",
                "method": "PUT",
                "url": gw_tenant_url,
                "payload": gw_payload,
            }
        else:
            gw_token = resolve_env_token(args.voice_admin_token_env, required=True)
            http_status, resp_body = http_json_request(
                "PUT", gw_tenant_url, token=gw_token, body=gw_payload
            )
            voice_gw_result = {
                "status": "enrolled",
                "httpStatus": http_status,
                "url": gw_tenant_url,
                "response": resp_body,
            }

    report = {
        "ok": True,
        "mode": "cloud-enroll",
        "dryRun": dry_run,
        "deviceId": device_id,
        "ring": ring,
        "tenantId": tenant_id,
        "otaRelease": ota_result,
        "voiceIdentity": voice_identity_result,
        "voiceGateway": voice_gw_result,
    }
    print(json.dumps(report, indent=2, ensure_ascii=False))
    return 0


def check_env_for_vendor_keys(env_path: Path) -> list[str]:
    findings: list[str] = []
    if not env_path.is_file():
        return findings
    raw = env_path.read_text(encoding="utf-8", errors="replace")
    if "PRIVATE KEY" in raw:
        findings.append(f"{env_path.name}: contains PRIVATE KEY material")
    parsed = parse_env_file(env_path)
    for key, val in parsed.items():
        if key in FORBIDDEN_VENDOR_ENV_KEYS:
            findings.append(f"{env_path.name}: forbidden key {key} present")
        if val and any(val.startswith(prefix) for prefix in FORBIDDEN_VALUE_PREFIXES):
            findings.append(f"{env_path.name}: key {key} contains vendor API secret prefix")
    return findings


def run_verify_checks(
    root: Path,
    *,
    check_systemd: bool = False,
    allow_http_gateway: bool = False,
) -> dict[str, Any]:
    checks: list[dict[str, Any]] = []

    def add_check(name: str, passed: bool, detail: str, *, skipped: bool = False) -> None:
        entry: dict[str, Any] = {"name": name, "pass": passed, "detail": detail}
        if skipped:
            entry["skipped"] = True
        checks.append(entry)

    board_profile_path = root_path(root, "/etc/doso/board-profile.json")
    ota_env_path = root_path(root, "/etc/doso/ota.env")
    brainstem_env_path = root_path(root, "/etc/doso/brainstem.env")
    voice_env_path = root_path(root, "/etc/doso/voice.env")

    ota_env = parse_env_file(ota_env_path)
    brainstem_env = parse_env_file(brainstem_env_path)
    voice_env = parse_env_file(voice_env_path)

    # 1. Valid board-profile.json & env alignment
    profile: dict[str, Any] | None = None
    try:
        profile = load_board_profile_file(board_profile_path, strict_keys=False)
        mismatches: list[str] = []
        for name, env_map in (("ota.env", ota_env), ("brainstem.env", brainstem_env)):
            if env_map.get("DOSO_BOARD_PROFILE", "").strip() != "/etc/doso/board-profile.json":
                mismatches.append(f"{name}: DOSO_BOARD_PROFILE != /etc/doso/board-profile.json")
            hw = env_map.get("DOSO_HARDWARE_REVISION", "").strip()
            if hw != profile["hardwareRevision"]:
                mismatches.append(
                    f"{name}: DOSO_HARDWARE_REVISION={hw!r} != {profile['hardwareRevision']!r}"
                )
        if mismatches:
            add_check("board_profile_valid", False, "; ".join(mismatches))
        else:
            add_check(
                "board_profile_valid",
                True,
                f"boardId={profile['boardId']} arch={profile['arch']} slotBackend={profile['systemSlotBackend']}",
            )
    except ProvisionError as exc:
        add_check("board_profile_valid", False, str(exc))

    # 2. Device identity Ed25519 keypair
    dev_priv = root_path(root, "/etc/doso/device-identity.key.pem")
    dev_pub = root_path(root, "/etc/doso/device-identity.pub.pem")
    ok_dev, detail_dev = verify_ed25519_keypair(dev_priv, dev_pub)
    add_check("device_identity_keypair", ok_dev, detail_dev)

    # 3. Health signing Ed25519 keypair
    health_priv = root_path(root, "/etc/doso/health-signing.key.pem")
    health_pub = root_path(root, "/etc/doso/health-signing.pub.pem")
    ok_health, detail_health = verify_ed25519_keypair(health_priv, health_pub)
    add_check("health_signing_keypair", ok_health, detail_health)

    # 4. Zero vendor API keys (and no pinned DOSO_VOICE_VERSION)
    secret_findings: list[str] = []
    for env_path in (ota_env_path, brainstem_env_path, voice_env_path):
        secret_findings.extend(check_env_for_vendor_keys(env_path))
    for leaked_file in ("dashscope.env", "huoshan.env"):
        leaked_path = root_path(root, f"/opt/doso/data/voice/runtime/{leaked_file}")
        if leaked_path.exists():
            secret_findings.append(f"forbidden runtime vendor file exists: {leaked_file}")
    if voice_env.get("DOSO_VOICE_VERSION", "").strip():
        secret_findings.append(
            "voice.env: DOSO_VOICE_VERSION must not be pinned (breaks release.json version parity)"
        )
    if secret_findings:
        add_check("zero_vendor_keys", False, "; ".join(secret_findings))
    else:
        add_check("zero_vendor_keys", True, "no vendor API keys or forbidden secret files found")

    # 5. :5054 loopback bind (and :13147 loopback bind)
    policy_listen = brainstem_env.get("DOSO_POLICY_ADMIN_LISTEN", "").strip()
    ota_bind = ota_env.get("DOSO_OTA_BIND", "").strip()
    bind_errors: list[str] = []
    if not policy_listen:
        bind_errors.append("brainstem.env missing DOSO_POLICY_ADMIN_LISTEN")
    elif not is_loopback_listen(policy_listen) or not policy_listen.endswith(":5054"):
        bind_errors.append(
            f"DOSO_POLICY_ADMIN_LISTEN must bind loopback :5054, got {policy_listen!r}"
        )
    if ota_bind and not is_loopback_listen(ota_bind):
        bind_errors.append(f"DOSO_OTA_BIND must bind loopback, got {ota_bind!r}")
    if bind_errors:
        add_check("policy_admin_loopback_bind", False, "; ".join(bind_errors))
    else:
        add_check(
            "policy_admin_loopback_bind",
            True,
            f"DOSO_POLICY_ADMIN_LISTEN={policy_listen}, DOSO_OTA_BIND={ota_bind or 'default'}",
        )

    # 6. Health verify key wired + hardware OTA safety gates enabled
    health_wiring_errors: list[str] = []
    wired_pub = ota_env.get("DOSO_OTA_HEALTH_VERIFY_KEY", "").strip()
    wired_priv = brainstem_env.get("DOSO_HEALTH_SIGNING_KEY", "").strip()
    if not wired_pub:
        health_wiring_errors.append("ota.env missing DOSO_OTA_HEALTH_VERIFY_KEY")
    else:
        try:
            wired_pub_path = root_path(root, wired_pub)
            if not wired_pub_path.is_file():
                health_wiring_errors.append(f"DOSO_OTA_HEALTH_VERIFY_KEY file missing: {wired_pub}")
            elif health_pub.is_file():
                if normalize_pem_bytes(wired_pub_path.read_bytes()) != normalize_pem_bytes(
                    health_pub.read_bytes()
                ):
                    health_wiring_errors.append(
                        "DOSO_OTA_HEALTH_VERIFY_KEY does not match health-signing.pub.pem"
                    )
        except (ProvisionError, OSError, UnicodeDecodeError) as exc:
            health_wiring_errors.append(f"DOSO_OTA_HEALTH_VERIFY_KEY invalid: {exc}")
    if not wired_priv:
        health_wiring_errors.append("brainstem.env missing DOSO_HEALTH_SIGNING_KEY")
    else:
        try:
            wired_priv_path = root_path(root, wired_priv)
            if not wired_priv_path.is_file():
                health_wiring_errors.append(f"DOSO_HEALTH_SIGNING_KEY file missing: {wired_priv}")
        except ProvisionError as exc:
            health_wiring_errors.append(f"DOSO_HEALTH_SIGNING_KEY invalid: {exc}")
    if not is_truthy(ota_env.get("DOSO_OTA_REQUIRE_ALL_MOTORS_ONLINE")):
        health_wiring_errors.append("ota.env DOSO_OTA_REQUIRE_ALL_MOTORS_ONLINE must be enabled (=1)")
    if not is_truthy(ota_env.get("DOSO_OTA_REQUIRE_IMU_FRESH")):
        health_wiring_errors.append("ota.env DOSO_OTA_REQUIRE_IMU_FRESH must be enabled (=1)")
    ota_verify_key = ota_env.get("DOSO_OTA_VERIFY_KEY", "").strip()
    if not ota_verify_key:
        health_wiring_errors.append("ota.env missing DOSO_OTA_VERIFY_KEY")
    else:
        try:
            vk_path = root_path(root, ota_verify_key)
            if vk_path.is_file():
                validate_ed25519_public_pem_bytes(vk_path.read_bytes())
        except (ProvisionError, OSError, UnicodeDecodeError) as exc:
            health_wiring_errors.append(f"DOSO_OTA_VERIFY_KEY invalid: {exc}")
    if health_wiring_errors:
        add_check("health_verify_key_wired", False, "; ".join(health_wiring_errors))
    else:
        add_check(
            "health_verify_key_wired",
            True,
            f"verify_key={wired_pub}, motors_gate=1, imu_gate=1",
        )

    # 7. Gateway mode & consistent device identity across env files
    gw_errors: list[str] = []
    for name, p in (
        ("ota.env", ota_env_path),
        ("brainstem.env", brainstem_env_path),
        ("voice.env", voice_env_path),
    ):
        if not p.is_file():
            gw_errors.append(f"{name} missing")
    ids = {
        "ota.env": ota_env.get("DOSO_DEVICE_ID", "").strip(),
        "brainstem.env": brainstem_env.get("DOSO_DEVICE_ID", "").strip(),
        "voice.env": voice_env.get("DOSO_DEVICE_ID", "").strip(),
    }
    non_empty_ids = {v for v in ids.values() if v}
    if any(not v for v in ids.values()):
        gw_errors.append("DOSO_DEVICE_ID missing in one or more env files")
    elif len(non_empty_ids) != 1:
        gw_errors.append(f"DOSO_DEVICE_ID mismatch across env files: {ids}")
    if voice_env.get("DOSO_CLOUD_MODE", "").strip().lower() != "gateway":
        gw_errors.append("voice.env DOSO_CLOUD_MODE must be 'gateway'")
    for label_u, raw_u in (
        ("ota.env DOSO_OTA_CLOUD_URL", ota_env.get("DOSO_OTA_CLOUD_URL", "")),
        ("voice.env DOSO_VOICE_GATEWAY_URL", voice_env.get("DOSO_VOICE_GATEWAY_URL", "")),
        ("voice.env DOSO_VOICE_TOKEN_URL", voice_env.get("DOSO_VOICE_TOKEN_URL", "")),
    ):
        try:
            validate_http_url(raw_u, label_u, allow_http=allow_http_gateway)
        except ProvisionError as exc:
            gw_errors.append(str(exc))
    if gw_errors:
        add_check("gateway_and_identity_wired", False, "; ".join(gw_errors))
    else:
        did = next(iter(non_empty_ids))
        add_check(
            "gateway_and_identity_wired",
            True,
            f"deviceId={did}, cloud_mode=gateway, urls verified",
        )

    # 8. Watchdog & systemd units (when --check-systemd is passed)
    if not check_systemd:
        add_check(
            "systemd_and_watchdogs",
            True,
            "skipped (--check-systemd not set)",
            skipped=True,
        )
    else:
        sd_errors: list[str] = []
        required_units = (
            "/etc/systemd/system/doso-ota.service",
            "/etc/systemd/system/doso-brainstem.service",
            "/etc/systemd/system/doso-brainstem-watchdog.service",
            "/etc/systemd/system/doso-voice.service",
        )
        for unit in required_units:
            if not root_path(root, unit).is_file():
                sd_errors.append(f"missing unit: {unit}")
        bs_unit = root_path(root, "/etc/systemd/system/doso-brainstem.service")
        if bs_unit.is_file():
            bs_text = bs_unit.read_text(encoding="utf-8", errors="replace")
            if "OnFailure=doso-brainstem-watchdog.service" not in bs_text:
                sd_errors.append(
                    "doso-brainstem.service missing OnFailure=doso-brainstem-watchdog.service"
                )
        watchdog_candidates = (
            (
                "brainstem watchdog",
                (
                    "/opt/doso/bin/doso-brainstem-watchdog.sh",
                    "/opt/doso/current/deploy/doso-brainstem-watchdog.sh",
                ),
            ),
            (
                "voice watchdog",
                (
                    "/opt/doso/bin/doso-voice-watchdog.sh",
                    "/opt/doso/components/voice/current/deploy/doso-voice-watchdog.sh",
                ),
            ),
        )
        for desc, paths in watchdog_candidates:
            found = next((root_path(root, p) for p in paths if root_path(root, p).is_file()), None)
            if found is None:
                sd_errors.append(f"missing {desc} ({' or '.join(paths)})")
            else:
                if b"\r" in found.read_bytes():
                    sd_errors.append(f"{desc} contains CR bytes (must be pure LF): {found}")
        if sd_errors:
            add_check("systemd_and_watchdogs", False, "; ".join(sd_errors))
        else:
            add_check("systemd_and_watchdogs", True, "required systemd units and LF watchdogs present")

    passed_count = sum(1 for c in checks if c["pass"])
    failed_count = len(checks) - passed_count
    return {
        "pass": failed_count == 0,
        "root": str(root),
        "passedCount": passed_count,
        "failedCount": failed_count,
        "checks": checks,
    }


def cmd_verify(args: argparse.Namespace) -> int:
    root = normalize_root(args.root)
    report = run_verify_checks(
        root,
        check_systemd=bool(args.check_systemd),
        allow_http_gateway=bool(args.allow_http_gateway),
    )
    print(json.dumps(report, indent=2, ensure_ascii=False))
    return 0 if report["pass"] else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="doso-provision.py",
        description="Zero-touch factory provisioning, cloud enrollment, and QC verification for DOSO robots.",
    )
    parser.add_argument(
        "--mode",
        required=True,
        choices=("robot", "cloud-enroll", "verify"),
        help="Operation mode: robot | cloud-enroll | verify",
    )

    # Shared / robot mode options
    parser.add_argument(
        "--root",
        default="/",
        help="Target filesystem root (default '/'; use a temp dir for non-root staging/testing)",
    )
    parser.add_argument(
        "--board",
        choices=ALLOWED_BOARDS,
        help="Target board profile ID (rdk-s100p | rk3588)",
    )
    parser.add_argument(
        "--board-profile-src",
        type=Path,
        default=None,
        help="Explicit path to a BoardProfile JSON file (overrides --board lookup)",
    )
    parser.add_argument(
        "--board-profiles-dir",
        type=Path,
        default=None,
        help="Directory containing <board>.json profiles (defaults to repo board-profiles/)",
    )
    parser.add_argument(
        "--device-id",
        default=None,
        help="Robot device ID (default: reuse existing DOSO_DEVICE_ID or generate UUID v4)",
    )
    parser.add_argument("--label", default=None, help="Human-readable robot label (e.g. thunder-004)")
    parser.add_argument("--model", default=DEFAULT_MODEL, help=f"Robot model (default: {DEFAULT_MODEL})")
    parser.add_argument(
        "--ring",
        default=None,
        help="Fleet rollout ring: dev | canary | prod (default: prod in robot mode, bundle value in cloud-enroll)",
    )
    parser.add_argument("--tenant-id", default=None, help="Multi-tenant Voice Gateway tenant_id")
    parser.add_argument("--tag", action="append", default=[], help="Extra device tag (repeatable)")
    parser.add_argument(
        "--gateway-url",
        default=DEFAULT_GATEWAY_URL,
        help=f"Base DOSO cloud API URL (default: {DEFAULT_GATEWAY_URL})",
    )
    parser.add_argument("--ota-url", default=None, help="Override OTA cloud URL (default: <gateway-url>/ota)")
    parser.add_argument(
        "--voice-gateway-url",
        default=None,
        help="Override Voice Gateway URL (default: <gateway-url>/voice)",
    )
    parser.add_argument(
        "--voice-token-url",
        default=None,
        help="Override Voice Token URL (default: <gateway-url>/functions/v1/voice-token)",
    )
    parser.add_argument("--bootloader-version", default=DEFAULT_BOOTLOADER_VERSION)
    parser.add_argument("--brainstem-version", default=DEFAULT_BRAINSTEM_VERSION)
    parser.add_argument("--brainstem-release", default=DEFAULT_BRAINSTEM_RELEASE)
    parser.add_argument("--ota-verify-key", default=DEFAULT_OTA_VERIFY_KEY)
    parser.add_argument(
        "--ota-verify-key-src",
        type=Path,
        default=None,
        help="Optional path to cloud release-signing.pub.pem to copy into --root",
    )
    parser.add_argument("--poll-interval-secs", type=int, default=DEFAULT_POLL_INTERVAL_SECS)
    parser.add_argument(
        "--rotate-keys",
        action="store_true",
        help="Force regeneration of existing Ed25519 keypairs (OFF by default for idempotency)",
    )
    parser.add_argument(
        "--bundle-out",
        type=Path,
        default=None,
        help="Path to write public-key-only enrollment bundle JSON (--mode robot)",
    )

    # cloud-enroll mode options
    parser.add_argument(
        "--bundle",
        type=Path,
        default=None,
        help="Path to public enrollment bundle JSON produced by --mode robot (--mode cloud-enroll)",
    )
    parser.add_argument(
        "--ota-token-env",
        default="DOSO_RELEASE_API_TOKEN",
        help="Env var holding Bearer token for doso-ota-release (default: DOSO_RELEASE_API_TOKEN)",
    )
    parser.add_argument(
        "--voice-admin-token-env",
        default="DOSO_VOICE_ADMIN_TOKEN",
        help="Env var holding Bearer token for doso-voice-gateway admin API (default: DOSO_VOICE_ADMIN_TOKEN)",
    )
    parser.add_argument(
        "--voice-identity-api-url",
        default=None,
        help="Optional admin HTTP/RPC URL to POST voice identity registration directly",
    )
    parser.add_argument(
        "--voice-identity-token-env",
        default="DOSO_VOICE_IDENTITY_API_TOKEN",
        help="Optional env var holding Bearer token for --voice-identity-api-url",
    )
    parser.add_argument("--rpm", type=int, default=60, help="Voice identity RPM limit (default: 60)")
    parser.add_argument(
        "--daily-tokens", type=int, default=500000, help="Voice daily token limit (default: 500000)"
    )
    parser.add_argument(
        "--daily-audio-sec",
        type=int,
        default=14400,
        help="Voice daily audio seconds limit (default: 14400)",
    )
    parser.add_argument(
        "--sql-out",
        type=Path,
        default=None,
        help="Optional file path to write idempotent Supabase voice identity SQL",
    )
    parser.add_argument(
        "--clear-tenant",
        action="store_true",
        help="Explicitly clear device tenant override in doso-voice-gateway",
    )
    parser.add_argument(
        "--skip-voice-gateway",
        action="store_true",
        help="Skip doso-voice-gateway tenant mapping call",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Preview planned HTTP calls and SQL without mutating cloud state",
    )

    # verify mode options
    parser.add_argument(
        "--check-systemd",
        action="store_true",
        help="Also verify systemd unit files and LF watchdog scripts under --root",
    )
    parser.add_argument(
        "--allow-http-gateway",
        action="store_true",
        help="Allow http:// (non-TLS) gateway URLs during local lab verification",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        if args.mode == "robot":
            if args.ring is None:
                args.ring = "prod"
            return cmd_robot(args)
        if args.mode == "cloud-enroll":
            return cmd_cloud_enroll(args)
        if args.mode == "verify":
            return cmd_verify(args)
        raise ProvisionError(f"unsupported mode: {args.mode!r}")
    except ProvisionError as exc:
        print(json.dumps({"ok": False, "error": str(exc)}, ensure_ascii=False), file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
