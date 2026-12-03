#!/usr/bin/env python3
"""Automated End-to-End OTA Rollout, Auto-Rollback, Circuit-Breaker & Kill-Switch Simulator.

Spawns real local `doso-ota-release` and `doso-ota` binaries with a local loopback HTTP
artifact + health mock server and an ephemeral Ed25519 keypair in temp directories.
ZERO physical robot and ZERO external internet required.

Verifies the complete 4-stage production OTA lifecycle:
  1. Publish valid v1.0.0 (brainstem_release + voice component_release + release_bundle)
     and launch staged canary rollout (ring=canary, maxDevices=1, maxFailureCount=1).
  2. Real `doso-ota` canary device polls `doso-ota-release`, downloads from local mock
     HTTP artifact server, verifies Ed25519 + SHA-256, installs, passes health checks,
     and reports `succeeded` (phaseHistory verified).
  3. Publish intentionally unhealthy v1.1.0 -> canary device installs, fails health check,
     `doso-ota` automatically rolls back to `last-known-good` (`rolled_back`), and
     `doso-ota-release` automatically trips Circuit Breaker (`paused_circuit_open`) so a
     2nd canary device (`canary-02`) is NOT dispatched the bad release.
  4. Publish v1.2.0, schedule pre-switch job -> invoke `POST /v1/releases/{id}/revoke` ->
     verify pre-switch job cancels (`terminal: true, phase: "cancelled", manifest: null`)
     and `/v1/public/firmware/latest` cleanly falls back to v1.0.0.
"""

from __future__ import annotations

import argparse
import base64
import datetime as dt
import gzip
import hashlib
import http.server
import io
import json
import os
import secrets
import shutil
import socket
import subprocess
import tarfile
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

# --- Pure-Python RFC 8032 Ed25519 keypair generation (zero external dependencies) ---

_ED25519_P = (1 << 255) - 19
_ED25519_D = (-121665 * pow(121666, _ED25519_P - 2, _ED25519_P)) % _ED25519_P
_ED25519_BY = (4 * pow(5, _ED25519_P - 2, _ED25519_P)) % _ED25519_P
_ED25519_BX = 15112221349535400772501151409588531511454012693041857206046113283949847762202
_ED25519_B = (_ED25519_BX, _ED25519_BY, 1, (_ED25519_BX * _ED25519_BY) % _ED25519_P)

_PKCS8_ED25519_PREFIX = bytes.fromhex("302e020100300506032b657004220420")
_SPKI_ED25519_PREFIX = bytes.fromhex("302a300506032b6570032100")


def _ed_point_add(
    p1: tuple[int, int, int, int],
    p2: tuple[int, int, int, int],
) -> tuple[int, int, int, int]:
    x1, y1, z1, t1 = p1
    x2, y2, z2, t2 = p2
    p = _ED25519_P
    a = ((y1 - x1) * (y2 - x2)) % p
    b = ((y1 + x1) * (y2 + x2)) % p
    c = (t1 * 2 * _ED25519_D * t2) % p
    d = (z1 * 2 * z2) % p
    e = (b - a) % p
    f = (d - c) % p
    g = (d + c) % p
    h = (b + a) % p
    return ((e * f) % p, (g * h) % p, (f * g) % p, (e * h) % p)


def _ed_scalar_mult(
    point: tuple[int, int, int, int],
    scalar: int,
) -> tuple[int, int, int, int]:
    acc = (0, 1, 1, 0)
    cur = point
    k = scalar
    while k > 0:
        if k & 1:
            acc = _ed_point_add(acc, cur)
        cur = _ed_point_add(cur, cur)
        k >>= 1
    return acc


def ed25519_public_key_from_seed(seed: bytes) -> bytes:
    """Derive 32-byte RFC 8032 Ed25519 public key from a 32-byte seed."""
    if len(seed) != 32:
        raise ValueError("Ed25519 seed must be 32 bytes")
    digest = hashlib.sha512(seed).digest()
    scalar = int.from_bytes(digest[:32], "little")
    scalar &= (1 << 254) - 8
    scalar |= 1 << 254
    x, y, z, _ = _ed_scalar_mult(_ED25519_B, scalar)
    z_inv = pow(z, _ED25519_P - 2, _ED25519_P)
    x_aff = (x * z_inv) % _ED25519_P
    y_aff = (y * z_inv) % _ED25519_P
    encoded = bytearray(y_aff.to_bytes(32, "little"))
    if x_aff & 1:
        encoded[31] |= 0x80
    return bytes(encoded)


def _pem_encode(label: str, der: bytes) -> str:
    b64 = base64.b64encode(der).decode("ascii")
    lines = [b64[i : i + 64] for i in range(0, len(b64), 64)]
    return f"-----BEGIN {label}-----\n" + "\n".join(lines) + f"\n-----END {label}-----\n"


def generate_ed25519_keypair_pem(seed: bytes | None = None) -> tuple[str, str]:
    """Generate ephemeral (private_pkcs8_pem, public_spki_pem) for Ed25519."""
    raw_seed = secrets.token_bytes(32) if seed is None else seed
    pub = ed25519_public_key_from_seed(raw_seed)
    priv_pem = _pem_encode("PRIVATE KEY", _PKCS8_ED25519_PREFIX + raw_seed)
    pub_pem = _pem_encode("PUBLIC KEY", _SPKI_ED25519_PREFIX + pub)
    return priv_pem, pub_pem


# --- Archive & filesystem helpers ---


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def build_tar_gz_bytes(files: dict[str, bytes]) -> bytes:
    """Create a deterministic tar.gz archive including SHA256SUMS."""
    entries = dict(files)
    sums_lines = [
        f"{sha256_hex(entries[rel])}  {rel}"
        for rel in sorted(entries.keys())
        if rel != "SHA256SUMS"
    ]
    entries["SHA256SUMS"] = ("\n".join(sums_lines) + "\n").encode("utf-8")

    buf = io.BytesIO()
    with gzip.GzipFile(filename="", mode="wb", fileobj=buf, compresslevel=6, mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w") as tf:
            for rel in sorted(entries.keys()):
                payload = entries[rel]
                info = tarfile.TarInfo(name=rel)
                info.size = len(payload)
                info.mtime = 0
                info.uid = 0
                info.gid = 0
                info.uname = "root"
                info.gname = "root"
                info.mode = 0o755 if rel.startswith("bin/") else 0o644
                tf.addfile(info, io.BytesIO(payload))
    return buf.getvalue()


def build_brainstem_archive(version: str, release_id: str, *, healthy: bool) -> bytes:
    sim_meta = json.dumps(
        {"version": version, "releaseId": release_id, "healthy": healthy},
        indent=2,
        sort_keys=True,
    ).encode("utf-8")
    release_meta = json.dumps(
        {"component": "brainstem", "version": version, "releaseId": release_id},
        indent=2,
        sort_keys=True,
    ).encode("utf-8")
    return build_tar_gz_bytes(
        {
            "bin/doso-brainstem": f"#!/usr/bin/env sh\n# simulated brainstem {version}\n".encode("utf-8"),
            "lib/libdoso_shm_ipc.so": f"sim-ipc-{version}".encode("utf-8"),
            "release.json": release_meta,
            "sim-release.json": sim_meta,
        }
    )


def build_voice_archive(version: str, release_id: str, *, healthy: bool) -> bytes:
    sim_meta = json.dumps(
        {"version": version, "releaseId": release_id, "healthy": healthy},
        indent=2,
        sort_keys=True,
    ).encode("utf-8")
    release_meta = json.dumps(
        {"component": "voice", "version": version, "releaseId": release_id},
        indent=2,
        sort_keys=True,
    ).encode("utf-8")
    return build_tar_gz_bytes(
        {
            "askme/app.py": f"# simulated doso-voice {version}\nVERSION = '{version}'\n".encode("utf-8"),
            "release.json": release_meta,
            "sim-release.json": sim_meta,
        }
    )


def resolve_link_target(link: Path) -> Path | None:
    """Mirror doso-ota's cross-platform link resolution (symlink or Windows pointer file)."""
    if link.is_symlink():
        raw = os.readlink(link)
        if os.name == "nt" and raw.startswith("\\\\?\\"):
            raw = raw[4:]
        target = Path(raw)
    elif link.is_file():
        raw = link.read_text(encoding="utf-8").strip()
        if not raw:
            return None
        if os.name == "nt" and raw.startswith("\\\\?\\"):
            raw = raw[4:]
        target = Path(raw)
    else:
        return None
    if not target.is_absolute():
        return link.parent / target
    return target


def write_initial_link(link: Path, target: Path) -> None:
    link.parent.mkdir(parents=True, exist_ok=True)
    if link.exists() or link.is_symlink():
        if link.is_dir() and not link.is_symlink():
            shutil.rmtree(link)
        else:
            link.unlink()
    try:
        os.symlink(target, link, target_is_directory=True)
    except OSError:
        # Windows without symlink privileges: doso-ota supports plain-text pointer files
        link.write_text(str(target), encoding="utf-8")


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def clean_child_env(extra: dict[str, str]) -> dict[str, str]:
    env = dict(os.environ)
    for proxy_key in (
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ):
        env.pop(proxy_key, None)
    env.update(extra)
    return env


# --- Local HTTP helper (loopback bypasses proxy) ---


def loopback_request(
    method: str,
    url: str,
    *,
    token: str = "",
    json_body: Any = None,
    timeout_sec: float = 10.0,
) -> tuple[int, Any]:
    headers = {"Accept": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    data: bytes | None = None
    if json_body is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(json_body).encode("utf-8")
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(req, timeout=timeout_sec) as resp:
            status = getattr(resp, "status", 200)
            raw = resp.read()
    except urllib.error.HTTPError as exc:
        status = exc.code
        raw = exc.read()
    if not raw:
        return status, None
    try:
        return status, json.loads(raw.decode("utf-8"))
    except ValueError:
        return status, raw.decode("utf-8", errors="replace")


# --- Local Mock HTTP Server (OSS Artifacts + Simulated Brainstem/Voice Health) ---


class SimMockServer:
    """Serves signed OSS-style loopback artifact URLs + live simulated component health."""

    def __init__(
        self,
        *,
        bucket: str,
        brainstem_current_link: Path,
        voice_current_link: Path,
    ) -> None:
        self.bucket = bucket
        self.brainstem_current_link = brainstem_current_link
        self.voice_current_link = voice_current_link
        self._lock = threading.Lock()
        self.artifacts: dict[str, bytes] = {}
        self.downloads: list[str] = []
        self._last_bs_target: str | None = None
        self._bs_boot_gen: int = 0
        self._server = self._build_server()
        self.port = int(self._server.server_address[1])
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._server.shutdown()
        self._server.server_close()

    def put_artifact(self, object_key: str, data: bytes) -> None:
        clean_key = object_key.lstrip("/")
        with self._lock:
            self.artifacts[clean_key] = data

    def _next_brainstem_boot_id(self, version: str) -> str:
        target = resolve_link_target(self.brainstem_current_link)
        target_str = str(target) if target is not None else ""
        with self._lock:
            if self._last_bs_target is None:
                self._last_bs_target = target_str
            elif target_str != self._last_bs_target:
                self._last_bs_target = target_str
                self._bs_boot_gen += 1
            gen = self._bs_boot_gen
        return f"sim-boot-{version}-{gen}"

    def _read_active_sim_meta(self, link: Path, default_version: str) -> dict[str, Any]:
        target = resolve_link_target(link)
        if target is not None:
            meta_file = target / "sim-release.json"
            if meta_file.is_file():
                try:
                    return json.loads(meta_file.read_text(encoding="utf-8"))
                except ValueError:
                    pass
        return {"version": default_version, "releaseId": "", "healthy": True}

    def _build_server(self) -> http.server.ThreadingHTTPServer:
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: Any) -> None:
                return

            def _send_json(self, status: int, payload: Any) -> None:
                raw = json.dumps(payload).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self) -> None:  # noqa: N802
                parsed = urllib.parse.urlsplit(self.path)
                path = parsed.path

                if path == "/health":
                    meta = parent._read_active_sim_meta(parent.brainstem_current_link, "0.9.0")
                    ver = str(meta.get("version") or "0.9.0")
                    healthy = bool(meta.get("healthy", True))
                    boot_id = parent._next_brainstem_boot_id(ver)
                    payload = {
                        "ok": healthy,
                        "boot_id": boot_id,
                        "version": ver,
                        "release_id": "",
                        "brainstem_ready": healthy,
                        "strategy_ready": healthy,
                        "can_read_only": True,
                        "motor_output_enabled": False,
                        "cms_state": "grounded",
                        "online_mask": 0xFFFF,
                        "imu_fresh": True,
                        "vbus_min_v": 48.2,
                        "battery_percent": 95,
                        "low_voltage_lockout": False,
                        "battery_alert": "normal",
                    }
                    self._send_json(200 if healthy else 503, payload)
                    return

                if path == "/voice/api/status":
                    meta = parent._read_active_sim_meta(parent.voice_current_link, "0.9.0")
                    ver = str(meta.get("version") or "0.9.0")
                    healthy = bool(meta.get("healthy", True))
                    self._send_json(
                        200 if healthy else 503,
                        {"ok": healthy, "version": ver, "component": "voice"},
                    )
                    return

                prefix = f"/{parent.bucket}/"
                if path.startswith(prefix):
                    key = path[len(prefix) :]
                    with parent._lock:
                        blob = parent.artifacts.get(key)
                        if blob is not None:
                            parent.downloads.append(key)
                    if blob is None:
                        self._send_json(404, {"error": "artifact_not_found", "key": key})
                        return
                    self.send_response(200)
                    self.send_header("Content-Type", "application/gzip")
                    self.send_header("Content-Length", str(len(blob)))
                    self.end_headers()
                    self.wfile.write(blob)
                    return

                self._send_json(404, {"error": "not_found"})

        return http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)


# --- Binary resolution ---


def repo_root_from_script() -> Path:
    return Path(__file__).resolve().parents[2]


def resolve_binaries(
    *,
    repo_root: Path,
    release_bin: str | None,
    ota_bin: str | None,
    build: bool,
) -> tuple[Path, Path]:
    ext = ".exe" if os.name == "nt" else ""
    rel_path = Path(release_bin) if release_bin else (repo_root / "target" / "debug" / f"doso-ota-release{ext}")
    ota_path = Path(ota_bin) if ota_bin else (repo_root / "target" / "debug" / f"doso-ota{ext}")

    if build or not rel_path.is_file() or not ota_path.is_file():
        cmd = ["cargo", "build", "--bin", "doso-ota-release", "--bin", "doso-ota"]
        proc = subprocess.run(cmd, cwd=str(repo_root), check=False)
        if proc.returncode != 0:
            raise RuntimeError(f"cargo build failed with exit code {proc.returncode}")

    if not rel_path.is_file():
        raise FileNotFoundError(f"doso-ota-release binary not found: {rel_path}")
    if not ota_path.is_file():
        raise FileNotFoundError(f"doso-ota binary not found: {ota_path}")
    return rel_path, ota_path


class FatalSimulationError(RuntimeError):
    """Non-retryable simulation assertion failure."""


def wait_until(predicate, *, timeout_sec: float, interval_sec: float = 0.25, label: str) -> Any:
    deadline = time.monotonic() + timeout_sec
    last_exc: Exception | None = None
    while time.monotonic() < deadline:
        try:
            val = predicate()
            if val:
                return val
        except FatalSimulationError:
            raise
        except Exception as exc:  # noqa: BLE001
            last_exc = exc
        time.sleep(interval_sec)
    extra = f" (last_error={last_exc})" if last_exc else ""
    raise TimeoutError(f"Timed out after {timeout_sec:.1f}s waiting for {label}{extra}")


def make_release_template_payload(
    *,
    release_id: str,
    version: str,
    sequence: int,
    channel: str,
    artifact_type: str,
    object_key: str,
    artifact_bytes: bytes,
    health_timeout_ms: int = 10_000,
    component: str | None = None,
    systemd_unit: str | None = None,
    health_url: str | None = None,
) -> dict[str, Any]:
    now_ms = int(time.time() * 1000)
    manifest: dict[str, Any] = {
        "manifestVersion": 1,
        "releaseId": release_id,
        "channel": channel,
        "sequence": sequence,
        "version": version,
        "issuedAtMs": now_ms - 1000,
        "expiresAtMs": now_ms + 3_600_000,
        "model": "THUNDER 01",
        "hardwareRevision": "rdk-s100p",
        "minimumBootloaderVersion": "1.0.0",
        "minimumBrainstemVersion": "0.1.0",
        "minimumBatteryPercent": 20,
        "artifactType": artifact_type,
        "artifactUrl": "https://placeholder.invalid/signed-at-dispatch",
        "artifactSizeBytes": len(artifact_bytes),
        "artifactSha256": sha256_hex(artifact_bytes),
        "keyId": "sim-ed25519-k1",
        "rollbackPolicy": {
            "mode": "automatic",
            "healthTimeoutMs": health_timeout_ms,
        },
    }
    if component is not None:
        manifest["component"] = component
    if systemd_unit is not None:
        manifest["systemdUnit"] = systemd_unit
    if health_url is not None:
        manifest["healthUrl"] = health_url
    return {
        "manifest": manifest,
        "objectKey": object_key,
    }


def _terminate_proc(proc: subprocess.Popen[str] | None) -> str:
    if proc is None:
        return ""
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
    out = ""
    if proc.stdout is not None:
        try:
            out += proc.stdout.read() or ""
        except Exception:  # noqa: BLE001
            pass
        finally:
            try:
                proc.stdout.close()
            except Exception:  # noqa: BLE001
                pass
    return out


def run_simulation(
    *,
    repo_root: Path,
    release_bin: str | None = None,
    ota_bin: str | None = None,
    build: bool = False,
    keep_temp: bool = False,
    timeout_sec: float = 45.0,
) -> dict[str, Any]:
    started_at = time.monotonic()
    rel_bin_path, ota_bin_path = resolve_binaries(
        repo_root=repo_root,
        release_bin=release_bin,
        ota_bin=ota_bin,
        build=build,
    )

    tmp_dir_path = Path(tempfile.mkdtemp(prefix="doso-ota-e2e-sim-"))
    release_proc: subprocess.Popen[str] | None = None
    ota_proc: subprocess.Popen[str] | None = None
    mock_srv: SimMockServer | None = None
    stages: list[dict[str, Any]] = []

    try:
        # 0. Ephemeral Ed25519 keypair + directories + initial v0.9.0 robot state
        keys_dir = tmp_dir_path / "keys"
        keys_dir.mkdir(parents=True, exist_ok=True)
        priv_pem, pub_pem = generate_ed25519_keypair_pem()
        priv_key_path = keys_dir / "release-signing.key.pem"
        pub_key_path = keys_dir / "release-signing.pub.pem"
        priv_key_path.write_text(priv_pem, encoding="utf-8", newline="\n")
        pub_key_path.write_text(pub_pem, encoding="utf-8", newline="\n")

        robot_dir = tmp_dir_path / "robot"
        releases_dir = robot_dir / "opt" / "doso" / "releases"
        v090_dir = releases_dir / "0.9.0"
        (v090_dir / "bin").mkdir(parents=True, exist_ok=True)
        (v090_dir / "bin" / "doso-brainstem").write_text("sim-0.9.0\n", encoding="utf-8")
        (v090_dir / "release.json").write_text(
            json.dumps({"component": "brainstem", "version": "0.9.0", "releaseId": "rel-bs-0.9.0"}),
            encoding="utf-8",
        )
        (v090_dir / "sim-release.json").write_text(
            json.dumps({"version": "0.9.0", "releaseId": "rel-bs-0.9.0", "healthy": True}),
            encoding="utf-8",
        )
        current_link = robot_dir / "opt" / "doso" / "current"
        last_good_link = robot_dir / "opt" / "doso" / "last-known-good"
        write_initial_link(current_link, v090_dir)
        write_initial_link(last_good_link, v090_dir)

        components_root = robot_dir / "opt" / "doso" / "components"
        voice_v090_dir = components_root / "voice" / "releases" / "0.9.0"
        voice_v090_dir.mkdir(parents=True, exist_ok=True)
        (voice_v090_dir / "release.json").write_text(
            json.dumps({"component": "voice", "version": "0.9.0", "releaseId": "rel-voice-0.9.0"}),
            encoding="utf-8",
        )
        (voice_v090_dir / "sim-release.json").write_text(
            json.dumps({"version": "0.9.0", "releaseId": "rel-voice-0.9.0", "healthy": True}),
            encoding="utf-8",
        )
        voice_current_link = components_root / "voice" / "current"
        voice_last_good_link = components_root / "voice" / "last-known-good"
        write_initial_link(voice_current_link, voice_v090_dir)
        write_initial_link(voice_last_good_link, voice_v090_dir)

        boot_id_path = robot_dir / "run" / "doso" / "brainstem.boot_id"
        boot_id_path.parent.mkdir(parents=True, exist_ok=True)
        boot_id_path.write_text("sim-boot-0.9.0-0\n", encoding="utf-8")

        bucket = "doso-ota-sim"
        mock_srv = SimMockServer(
            bucket=bucket,
            brainstem_current_link=current_link,
            voice_current_link=voice_current_link,
        )
        mock_srv.start()

        # Start real doso-ota-release binary
        api_token = f"sim-api-token-{secrets.token_hex(16)}"
        release_root = tmp_dir_path / "release-state"
        release_root.mkdir(parents=True, exist_ok=True)
        devices_registry_path = tmp_dir_path / "devices.json"
        devices_registry_path.write_text(
            json.dumps(
                {
                    "canary-01": {
                        "model": "THUNDER 01",
                        "hardwareRevision": "rdk-s100p",
                        "enabled": True,
                        "ring": "canary",
                        "tags": ["sim"],
                    },
                    "canary-02": {
                        "model": "THUNDER 01",
                        "hardwareRevision": "rdk-s100p",
                        "enabled": True,
                        "ring": "canary",
                        "tags": ["sim"],
                    },
                },
                indent=2,
            ),
            encoding="utf-8",
        )

        release_port = pick_free_port()
        release_url = f"http://127.0.0.1:{release_port}"
        release_env = clean_child_env(
            {
                "DOSO_RELEASE_ROOT": str(release_root),
                "DOSO_RELEASE_DEVICE_REGISTRY": str(devices_registry_path),
                "DOSO_RELEASE_API_TOKEN": api_token,
                "DOSO_RELEASE_SIGNING_KEY": str(priv_key_path),
                "DOSO_RELEASE_SIGNING_KEY_ID": "sim-ed25519-k1",
                "DOSO_OSS_BUCKET": bucket,
                "DOSO_OSS_ENDPOINT": mock_srv.base_url,
                "DOSO_OSS_ACCESS_KEY_ID": "sim-ak-id",
                "DOSO_OSS_ACCESS_KEY_SECRET": "sim-ak-secret",
                "DOSO_OSS_SIGNED_URL_TTL_SECONDS": "600",
                "DOSO_ROLLOUT_AUTO_DISPATCH": "1",
                "DOSO_RELEASE_BIND": f"127.0.0.1:{release_port}",
            }
        )
        release_proc = subprocess.Popen(
            [str(rel_bin_path)],
            env=release_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )

        def _release_ready():
            if release_proc.poll() is not None:
                raise RuntimeError(
                    f"doso-ota-release exited prematurely (rc={release_proc.returncode}): {_terminate_proc(release_proc)}"
                )
            st, body = loopback_request("GET", f"{release_url}/health", timeout_sec=2.0)
            return st == 200 and isinstance(body, dict) and body.get("ready") is True

        wait_until(_release_ready, timeout_sec=15.0, label="doso-ota-release /health")

        # =====================================================================
        # STAGE 1: Publish valid v1.0.0 brainstem + voice + release_bundle + canary rollout
        # =====================================================================
        bs_100_bytes = build_brainstem_archive("1.0.0", "rel-bs-1.0.0", healthy=True)
        bs_100_key = "firmware/stable/rel-bs-1.0.0/brainstem-1.0.0.tar.gz"
        mock_srv.put_artifact(bs_100_key, bs_100_bytes)

        voice_100_bytes = build_voice_archive("1.0.0", "rel-voice-1.0.0", healthy=True)
        voice_100_key = "components/voice/stable/rel-voice-1.0.0/voice-1.0.0.tar.gz"
        mock_srv.put_artifact(voice_100_key, voice_100_bytes)

        st, resp_bs_100 = loopback_request(
            "POST",
            f"{release_url}/v1/releases",
            token=api_token,
            json_body=make_release_template_payload(
                release_id="rel-bs-1.0.0",
                version="1.0.0",
                sequence=10,
                channel="stable",
                artifact_type="brainstem_release",
                object_key=bs_100_key,
                artifact_bytes=bs_100_bytes,
                health_timeout_ms=10_000,
            ),
        )
        assert st in (200, 201), f"register rel-bs-1.0.0 failed: {st} {resp_bs_100}"

        st, resp_voice_100 = loopback_request(
            "POST",
            f"{release_url}/v1/releases",
            token=api_token,
            json_body=make_release_template_payload(
                release_id="rel-voice-1.0.0",
                version="1.0.0",
                sequence=10,
                channel="stable",
                artifact_type="component_release",
                object_key=voice_100_key,
                artifact_bytes=voice_100_bytes,
                health_timeout_ms=10_000,
                component="voice",
                systemd_unit="doso-voice.service",
                health_url=f"{mock_srv.base_url}/voice/api/status",
            ),
        )
        assert st in (200, 201), f"register rel-voice-1.0.0 failed: {st} {resp_voice_100}"

        st, resp_bundle_100 = loopback_request(
            "POST",
            f"{release_url}/v1/releases/bundle",
            token=api_token,
            json_body={
                "releaseId": "rel-bundle-1.0.0",
                "version": "1.0.0",
                "sequence": 10,
                "channel": "stable",
                "sourceReleaseIds": ["rel-bs-1.0.0", "rel-voice-1.0.0"],
                "minimumBootloaderVersion": "1.0.0",
                "minimumBrainstemVersion": "0.1.0",
                "minimumBatteryPercent": 20,
                "healthTimeoutMs": 10_000,
                "changelog": "E2E valid v1.0.0 brainstem + voice bundle",
            },
        )
        assert st in (200, 201), f"create rel-bundle-1.0.0 failed: {st} {resp_bundle_100}"

        st, resp_ro_100 = loopback_request(
            "POST",
            f"{release_url}/v1/rollouts",
            token=api_token,
            json_body={
                "rolloutId": "ro-v1-0-0-canary",
                "releaseId": "rel-bundle-1.0.0",
                "targetModel": "THUNDER 01",
                "targetHardwareRevision": "rdk-s100p",
                "stages": [
                    {
                        "name": "canary",
                        "ring": "canary",
                        "percent": 100,
                        "maxDevices": 1,
                        "bakeSeconds": 0,
                        "autoPromote": False,
                    }
                ],
                "circuitBreaker": {
                    "maxFailureCount": 1,
                    "maxFailureRate": 0.05,
                },
            },
        )
        assert st in (200, 201), f"create ro-v1-0-0-canary failed: {st} {resp_ro_100}"

        stages.append(
            {
                "stage": 1,
                "name": "publish_v1_bundle_and_canary_rollout",
                "pass": True,
                "details": {
                    "brainstemReleaseId": "rel-bs-1.0.0",
                    "voiceReleaseId": "rel-voice-1.0.0",
                    "bundleReleaseId": "rel-bundle-1.0.0",
                    "rolloutId": "ro-v1-0-0-canary",
                },
            }
        )

        # =====================================================================
        # STAGE 2: Start real `doso-ota` canary-01 -> polls, downloads, verifies,
        #          installs v1.0.0 bundle, passes health checks -> `succeeded`
        # =====================================================================
        ota_port = pick_free_port()
        ota_env = clean_child_env(
            {
                "DOSO_OTA_ROOT": str(robot_dir / "var" / "lib" / "doso-ota"),
                "DOSO_OTA_STAGING_DIR": str(robot_dir / "ota" / "staging"),
                "DOSO_OTA_RELEASES_DIR": str(releases_dir),
                "DOSO_OTA_CURRENT_LINK": str(current_link),
                "DOSO_OTA_LAST_GOOD_LINK": str(last_good_link),
                "DOSO_OTA_BOOT_ID": str(boot_id_path),
                "DOSO_OTA_VERIFY_KEY": str(pub_key_path),
                "DOSO_OTA_ALLOW_HTTP": "1",
                "DOSO_OTA_SKIP_RESTART": "1",
                "DOSO_OTA_BRAINSTEM_HEALTH_URL": f"{mock_srv.base_url}/health",
                "DOSO_OTA_CLOUD_URL": release_url,
                "DOSO_OTA_CLOUD_TOKEN": api_token,
                "DOSO_OTA_POLL_INTERVAL_SECS": "1",
                "DOSO_OTA_BIND": f"127.0.0.1:{ota_port}",
                "DOSO_DEVICE_ID": "canary-01",
                "DOSO_MODEL": "THUNDER 01",
                "DOSO_HARDWARE_REVISION": "rdk-s100p",
                "DOSO_BOOTLOADER_VERSION": "1.0.0",
                "DOSO_BRAINSTEM_VERSION": "0.9.0",
                "DOSO_BRAINSTEM_RELEASE": "0.9.0",
                "DOSO_BATTERY_PERCENT": "95",
                "DOSO_DEVICE_ONLINE": "true",
                "DOSO_TASK_RUNNING": "false",
                "DOSO_OTA_REQUIRE_CAN_READ_ONLY": "0",
            }
        )
        ota_proc = subprocess.Popen(
            [str(ota_bin_path), "serve"],
            env=ota_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )

        def _v100_job_succeeded():
            if ota_proc.poll() is not None:
                raise RuntimeError(
                    f"doso-ota exited prematurely (rc={ota_proc.returncode}): {_terminate_proc(ota_proc)}"
                )
            st_j, jobs = loopback_request(
                "GET",
                f"{release_url}/v1/jobs?device_id=canary-01",
                token=api_token,
            )
            if st_j != 200 or not isinstance(jobs, list):
                return None
            for job in jobs:
                if job.get("releaseId") == "rel-bundle-1.0.0":
                    phase = job.get("phase")
                    if phase == "succeeded":
                        return job
                    if phase in ("failed", "rolled_back", "recovery_required", "cancelled"):
                        raise FatalSimulationError(f"Expected v1.0.0 succeeded, got {phase}: {job}")
            return None

        job_100 = wait_until(_v100_job_succeeded, timeout_sec=timeout_sec, label="v1.0.0 bundle succeeded")
        phase_history_100 = [ev.get("phase") for ev in (job_100.get("phaseHistory") or [])]
        for expected_phase in ("scheduled", "downloading", "succeeded"):
            assert expected_phase in phase_history_100, (
                f"Expected '{expected_phase}' in v1.0.0 phaseHistory: {phase_history_100}"
            )
        active_bs_target = resolve_link_target(current_link)
        last_good_bs_target = resolve_link_target(last_good_link)
        active_voice_target = resolve_link_target(voice_current_link)
        assert active_bs_target is not None and active_bs_target.name == "1.0.0", (
            f"Expected brainstem current -> 1.0.0, got {active_bs_target}"
        )
        assert last_good_bs_target is not None and last_good_bs_target.name == "1.0.0", (
            f"Expected brainstem last-known-good -> 1.0.0, got {last_good_bs_target}"
        )
        assert active_voice_target is not None and active_voice_target.name == "1.0.0", (
            f"Expected voice current -> 1.0.0, got {active_voice_target}"
        )

        stages.append(
            {
                "stage": 2,
                "name": "canary_install_verify_and_succeed_v1",
                "pass": True,
                "details": {
                    "jobId": job_100.get("jobId"),
                    "phase": job_100.get("phase"),
                    "phaseHistory": phase_history_100,
                    "brainstemCurrent": active_bs_target.name,
                    "brainstemLastKnownGood": last_good_bs_target.name,
                    "voiceCurrent": active_voice_target.name,
                },
            }
        )

        # =====================================================================
        # STAGE 3: Publish intentionally unhealthy v1.1.0 -> canary-01 installs,
        #          fails health check -> auto rollback to 1.0.0 (`rolled_back`)
        #          -> Circuit Breaker automatically trips (`paused_circuit_open`)
        #          -> 2nd canary device (`canary-02`) is NOT dispatched bad release!
        # =====================================================================
        bs_110_bad_bytes = build_brainstem_archive("1.1.0", "rel-bs-1.1.0-bad", healthy=False)
        bs_110_key = "firmware/qa/rel-bs-1.1.0-bad/brainstem-1.1.0-bad.tar.gz"
        mock_srv.put_artifact(bs_110_key, bs_110_bad_bytes)

        st, resp_bs_110 = loopback_request(
            "POST",
            f"{release_url}/v1/releases",
            token=api_token,
            json_body=make_release_template_payload(
                release_id="rel-bs-1.1.0-bad",
                version="1.1.0",
                sequence=11,
                channel="qa",
                artifact_type="brainstem_release",
                object_key=bs_110_key,
                artifact_bytes=bs_110_bad_bytes,
                health_timeout_ms=2500,
            ),
        )
        assert st in (200, 201), f"register rel-bs-1.1.0-bad failed: {st} {resp_bs_110}"

        # Allow maxDevices=2 so canary-02 WOULD be eligible if circuit breaker did not trip!
        st, resp_ro_110 = loopback_request(
            "POST",
            f"{release_url}/v1/rollouts",
            token=api_token,
            json_body={
                "rolloutId": "ro-v1-1-0-bad-canary",
                "releaseId": "rel-bs-1.1.0-bad",
                "targetModel": "THUNDER 01",
                "targetHardwareRevision": "rdk-s100p",
                "stages": [
                    {
                        "name": "canary",
                        "ring": "canary",
                        "percent": 100,
                        "maxDevices": 2,
                        "bakeSeconds": 0,
                        "autoPromote": False,
                    }
                ],
                "circuitBreaker": {
                    "maxFailureCount": 1,
                    "maxFailureRate": 0.05,
                },
            },
        )
        assert st in (200, 201), f"create ro-v1-1-0-bad-canary failed: {st} {resp_ro_110}"

        def _v110_rolled_back():
            if ota_proc.poll() is not None:
                raise RuntimeError(
                    f"doso-ota exited during v1.1.0 rollback (rc={ota_proc.returncode}): {_terminate_proc(ota_proc)}"
                )
            st_j, jobs = loopback_request(
                "GET",
                f"{release_url}/v1/jobs?device_id=canary-01",
                token=api_token,
            )
            if st_j != 200 or not isinstance(jobs, list):
                return None
            for job in jobs:
                if job.get("releaseId") == "rel-bs-1.1.0-bad":
                    phase = job.get("phase")
                    if phase == "rolled_back":
                        return job
                    if phase in ("succeeded", "failed", "recovery_required", "cancelled"):
                        raise FatalSimulationError(f"Expected v1.1.0 rolled_back, got {phase}: {job}")
            return None

        job_110 = wait_until(_v110_rolled_back, timeout_sec=timeout_sec, label="v1.1.0 auto rollback")
        phase_history_110 = [ev.get("phase") for ev in (job_110.get("phaseHistory") or [])]

        # Confirm robot symlink rolled back to 1.0.0
        post_rb_target = resolve_link_target(current_link)
        assert post_rb_target is not None and post_rb_target.name == "1.0.0", (
            f"Expected current link rolled back to 1.0.0, got {post_rb_target}"
        )

        # Confirm circuit breaker tripped automatically on doso-ota-release
        st_ro, ro_110 = loopback_request(
            "GET",
            f"{release_url}/v1/rollouts/ro-v1-1-0-bad-canary",
            token=api_token,
        )
        assert st_ro == 200 and isinstance(ro_110, dict), f"get rollout failed: {st_ro} {ro_110}"
        assert ro_110.get("status") == "paused_circuit_open", (
            f"Expected rollout paused_circuit_open, got {ro_110.get('status')}: {ro_110}"
        )
        cb_state = ro_110.get("circuitBreakerState") or {}
        assert cb_state.get("open") is True, f"Expected circuitBreakerState.open=True: {cb_state}"
        assert cb_state.get("failureCount") == 1, f"Expected failureCount=1: {cb_state}"

        # Confirm 2nd canary device is NOT dispatched the bad release (204 No Content or 200 {job: null})
        st_c2, next_c2 = loopback_request(
            "GET",
            f"{release_url}/v1/agent/devices/canary-02/next-job",
            token=api_token,
        )
        c2_dispatched = not (
            (st_c2 == 204 and next_c2 is None)
            or (st_c2 == 200 and isinstance(next_c2, dict) and next_c2.get("job") is None)
        )
        assert not c2_dispatched, (
            f"Circuit breaker FAILED: canary-02 received unexpected next-job response: {st_c2} {next_c2}"
        )

        stages.append(
            {
                "stage": 3,
                "name": "bad_package_auto_rollback_and_circuit_breaker",
                "pass": True,
                "details": {
                    "jobId": job_110.get("jobId"),
                    "phase": job_110.get("phase"),
                    "phaseHistory": phase_history_110,
                    "rolledBackCurrentTarget": post_rb_target.name,
                    "rolloutStatus": ro_110.get("status"),
                    "circuitBreakerState": cb_state,
                    "secondCanaryHttpStatus": st_c2,
                    "secondCanaryDispatched": c2_dispatched,
                },
            }
        )

        # =====================================================================
        # STAGE 4: Publish v1.2.0, schedule pre-switch job -> revoke release ->
        #          verify pre-switch job cancels (`terminal:true, phase:"cancelled"`)
        #          and `/v1/public/firmware/latest` falls back cleanly to v1.0.0!
        # =====================================================================
        bs_120_bytes = build_brainstem_archive("1.2.0", "rel-bs-1.2.0", healthy=True)
        bs_120_key = "firmware/stable/rel-bs-1.2.0/brainstem-1.2.0.tar.gz"
        mock_srv.put_artifact(bs_120_key, bs_120_bytes)

        st, resp_bs_120 = loopback_request(
            "POST",
            f"{release_url}/v1/releases",
            token=api_token,
            json_body=make_release_template_payload(
                release_id="rel-bs-1.2.0",
                version="1.2.0",
                sequence=12,
                channel="stable",
                artifact_type="brainstem_release",
                object_key=bs_120_key,
                artifact_bytes=bs_120_bytes,
            ),
        )
        assert st in (200, 201), f"register rel-bs-1.2.0 failed: {st} {resp_bs_120}"

        st, resp_bundle_120 = loopback_request(
            "POST",
            f"{release_url}/v1/releases/bundle",
            token=api_token,
            json_body={
                "releaseId": "rel-bundle-1.2.0",
                "version": "1.2.0",
                "sequence": 12,
                "channel": "stable",
                "sourceReleaseIds": ["rel-bs-1.2.0", "rel-voice-1.0.0"],
                "minimumBootloaderVersion": "1.0.0",
                "minimumBrainstemVersion": "0.1.0",
                "minimumBatteryPercent": 20,
                "healthTimeoutMs": 10_000,
                "changelog": "E2E v1.2.0 kill-switch drill release",
            },
        )
        assert st in (200, 201), f"create rel-bundle-1.2.0 failed: {st} {resp_bundle_120}"

        latest_query = urllib.parse.urlencode(
            {"model": "THUNDER 01", "hardware_revision": "rdk-s100p"}
        )
        st_l1, latest_before = loopback_request("GET", f"{release_url}/v1/public/firmware/latest?{latest_query}")
        assert st_l1 == 200 and isinstance(latest_before, dict), f"latest before revoke failed: {st_l1} {latest_before}"
        before_rel = (latest_before.get("release") or {}).get("releaseId")
        assert before_rel == "rel-bundle-1.2.0", f"Expected latest=rel-bundle-1.2.0 before revoke, got {before_rel}"

        # Schedule pre-switch job for canary-02 (no agent polling canary-02, so it stays scheduled/pre-switch)
        st_job120, job_120 = loopback_request(
            "POST",
            f"{release_url}/v1/devices/canary-02/firmware/jobs",
            token=api_token,
            json_body={
                "releaseId": "rel-bundle-1.2.0",
                "idempotencyKey": "e2e-stage4-revoke-drill",
            },
        )
        assert st_job120 in (200, 201, 202) and isinstance(job_120, dict), (
            f"schedule pre-switch job failed: {st_job120} {job_120}"
        )
        job_120_id = job_120["jobId"]
        assert job_120.get("phase") == "scheduled", f"Expected scheduled job, got {job_120}"

        # Invoke Kill-Switch: POST /v1/releases/rel-bundle-1.2.0/revoke
        st_rev, rev_resp = loopback_request(
            "POST",
            f"{release_url}/v1/releases/rel-bundle-1.2.0/revoke",
            token=api_token,
            json_body={"reason": "e2e_kill_switch_drill"},
        )
        assert st_rev == 200 and isinstance(rev_resp, dict), f"revoke failed: {st_rev} {rev_resp}"
        cancelled_ids = rev_resp.get("cancelledJobIds") or []
        assert job_120_id in cancelled_ids, f"Expected {job_120_id} in cancelledJobIds={cancelled_ids}"

        # Verify agent job read reports terminal=true, phase="cancelled", manifest=null
        st_aj, agent_job = loopback_request(
            "GET",
            f"{release_url}/v1/agent/devices/canary-02/jobs/{job_120_id}",
            token=api_token,
        )
        assert st_aj == 200 and isinstance(agent_job, dict), f"agent_read_job failed: {st_aj} {agent_job}"
        assert agent_job.get("terminal") is True, f"Expected terminal=True: {agent_job}"
        assert agent_job.get("phase") == "cancelled", f"Expected phase=cancelled: {agent_job}"
        assert agent_job.get("manifest") is None, f"Expected manifest=None: {agent_job}"

        # Verify /v1/public/firmware/latest cleanly falls back to rel-bundle-1.0.0
        st_l2, latest_after = loopback_request("GET", f"{release_url}/v1/public/firmware/latest?{latest_query}")
        assert st_l2 == 200 and isinstance(latest_after, dict), f"latest after revoke failed: {st_l2} {latest_after}"
        after_rel = (latest_after.get("release") or {}).get("releaseId")
        assert after_rel == "rel-bundle-1.0.0", (
            f"Expected /latest fallback to rel-bundle-1.0.0, got {after_rel}"
        )

        # Direct query for revoked release returns HTTP 410 Gone
        revoked_query = urllib.parse.urlencode(
            {
                "model": "THUNDER 01",
                "hardware_revision": "rdk-s100p",
                "release_id": "rel-bundle-1.2.0",
            }
        )
        st_gone, gone_body = loopback_request("GET", f"{release_url}/v1/public/firmware/latest?{revoked_query}")
        assert st_gone == 410, f"Expected 410 Gone for revoked release, got {st_gone}: {gone_body}"

        stages.append(
            {
                "stage": 4,
                "name": "kill_switch_revoke_cancel_and_latest_fallback",
                "pass": True,
                "details": {
                    "revokedReleaseId": "rel-bundle-1.2.0",
                    "cancelledJobId": job_120_id,
                    "agentJobStatus": {
                        "terminal": agent_job.get("terminal"),
                        "phase": agent_job.get("phase"),
                        "manifest": agent_job.get("manifest"),
                    },
                    "publicLatestBefore": before_rel,
                    "publicLatestAfter": after_rel,
                    "revokedDirectHttpStatus": st_gone,
                },
            }
        )

        elapsed_sec = round(time.monotonic() - started_at, 2)
        return {
            "ok": True,
            "timestamp": dt.datetime.now(tz=dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "elapsedSec": elapsed_sec,
            "binaries": {
                "dosoOtaRelease": str(rel_bin_path),
                "dosoOta": str(ota_bin_path),
            },
            "downloadsServed": list(mock_srv.downloads),
            "stages": stages,
        }
    finally:
        _terminate_proc(ota_proc)
        _terminate_proc(release_proc)
        if mock_srv is not None:
            mock_srv.stop()
        if not keep_temp:
            shutil.rmtree(tmp_dir_path, ignore_errors=True)


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Automated E2E OTA lifecycle simulator (real local doso-ota-release + doso-ota)",
    )
    p.add_argument(
        "--repo-root",
        default=str(repo_root_from_script()),
        help="Path to robot-cloud workspace root",
    )
    p.add_argument("--release-bin", default=None, help="Path to doso-ota-release binary")
    p.add_argument("--ota-bin", default=None, help="Path to doso-ota binary")
    p.add_argument(
        "--build",
        action="store_true",
        help="Force `cargo build --bin doso-ota-release --bin doso-ota` before running",
    )
    p.add_argument(
        "--timeout-sec",
        type=float,
        default=45.0,
        help="Per-stage wait timeout in seconds (default: 45)",
    )
    p.add_argument("--keep-temp", action="store_true", help="Keep temporary simulation directory")
    p.add_argument("--json", action="store_true", help="Print JSON report only")
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    report = run_simulation(
        repo_root=Path(args.repo_root),
        release_bin=args.release_bin,
        ota_bin=args.ota_bin,
        build=args.build,
        keep_temp=args.keep_temp,
        timeout_sec=args.timeout_sec,
    )
    if args.json:
        print(json.dumps(report, ensure_ascii=False, indent=2))
    else:
        print(f"E2E OTA LIFECYCLE SIMULATION: PASS ({report['elapsedSec']}s)")
        for st in report["stages"]:
            print(f"  [PASS] Stage {st['stage']}: {st['name']}")
        print(json.dumps(report, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
