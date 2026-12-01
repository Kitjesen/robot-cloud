#!/usr/bin/env python3
"""DOSO OTA Release Console — zero-dependency local web server & API bridge.

Reuses tools/deploy/doso-ota-ops.py as the single source of truth for packaging,
OSS HMAC-SHA1 uploads, manifest template rendering, and cloud release API calls.
"""

from __future__ import annotations

import argparse
import atexit
from concurrent.futures import ThreadPoolExecutor
import importlib.util
import json
import mimetypes
import os
import re
import socket
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
import webbrowser
from http import HTTPStatus
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

if getattr(sys, "frozen", False) and hasattr(sys, "_MEIPASS"):
    _BUNDLE_ROOT = Path(getattr(sys, "_MEIPASS"))
    CONSOLE_DIR = _BUNDLE_ROOT
    WEB_DIR = _BUNDLE_ROOT / "web"
    REPO_ROOT = Path(sys.executable).resolve().parent
    OPS_SCRIPT_PATH = _BUNDLE_ROOT / "doso-ota-ops.py"
    ROBOT_OPS_PATH = _BUNDLE_ROOT / "robot_ops.py"
    PROVISION_OPS_PATH = _BUNDLE_ROOT / "provision_ops.py"
    FLEET_OPS_PATH = _BUNDLE_ROOT / "fleet_ops.py"
    CLOUD_OPS_PATH = _BUNDLE_ROOT / "cloud_ops.py"
else:
    CONSOLE_DIR = Path(__file__).resolve().parent
    WEB_DIR = CONSOLE_DIR / "web"
    REPO_ROOT = CONSOLE_DIR.parent.parent
    OPS_SCRIPT_PATH = REPO_ROOT / "tools" / "deploy" / "doso-ota-ops.py"
    ROBOT_OPS_PATH = CONSOLE_DIR / "robot_ops.py"
    PROVISION_OPS_PATH = CONSOLE_DIR / "provision_ops.py"
    FLEET_OPS_PATH = CONSOLE_DIR / "fleet_ops.py"
    CLOUD_OPS_PATH = CONSOLE_DIR / "cloud_ops.py"

MAX_JSON_BODY_BYTES = 2 * 1024 * 1024
MAX_UPLOAD_BYTES = 512 * 1024 * 1024
UPLOAD_CHUNK_BYTES = 65536
ANDROID_CHANNELS = ("prod", "qa", "beta")
ALLOWED_REMOTE_COMMAND_KINDS = frozenset(
    {
        "collect_logs",
        "ops_tunnel_ensure",
        "restart_service",
        "status_refresh",
        "rollback_firmware",
        "clear_recovery",
    }
)

CONFIG_KEYS = (
    "DOSO_OTA_CLOUD_URL",
    "DOSO_RELEASE_API_TOKEN",
    "DOSO_OSS_BUCKET",
    "DOSO_OSS_ENDPOINT",
    "DOSO_OSS_ACCESS_KEY_ID",
    "DOSO_OSS_ACCESS_KEY_SECRET",
    "DOSO_DEFAULT_MODEL",
    "DOSO_DEFAULT_HW_REV",
    "DOSO_SIGNING_KEY_ID",
    "DOSO_OPS_JUMP_HOST",
    "DOSO_OPS_JUMP_PORT",
    "DOSO_OPS_JUMP_USER",
    "DOSO_OPS_JUMP_KEY",
    "DOSO_OPS_ROBOT_USER",
    "DOSO_OPS_ROBOT_PASSWORD",
    "DOSO_OPS_ROBOT_KEY",
    "DOSO_ECS_INSTANCE_ID",
    "DOSO_ECS_REGION",
    "DOSO_ECS_ACCESS_KEY_ID",
    "DOSO_ECS_ACCESS_KEY_SECRET",
    "DOSO_MQTT_CA_CERT",
    "DOSO_MQTT_CA_KEY",
    "DOSO_GATEWAY_SIGNING_PUB",
    "DOSO_DEFAULT_OWNER_EMAIL",
    "DOSO_GITHUB_REPO",
    "DOSO_ANDROID_GITHUB_REPO",
    "DOSO_GITHUB_TOKEN",
)
SECRET_CONFIG_KEYS = frozenset(
    {
        "DOSO_RELEASE_API_TOKEN",
        "DOSO_OSS_ACCESS_KEY_ID",
        "DOSO_OSS_ACCESS_KEY_SECRET",
        "DOSO_OPS_ROBOT_PASSWORD",
        "DOSO_ECS_ACCESS_KEY_ID",
        "DOSO_ECS_ACCESS_KEY_SECRET",
        "DOSO_GITHUB_TOKEN",
    }
)
DEFAULT_CONFIG: dict[str, str] = {
    "DOSO_OTA_CLOUD_URL": "https://api.dosorobotics.com/ota",
    "DOSO_RELEASE_API_TOKEN": "",
    "DOSO_OSS_BUCKET": "doso-ota-prod-shanghai",
    "DOSO_OSS_ENDPOINT": "oss-cn-shanghai.aliyuncs.com",
    "DOSO_OSS_ACCESS_KEY_ID": "",
    "DOSO_OSS_ACCESS_KEY_SECRET": "",
    "DOSO_DEFAULT_MODEL": "THUNDER 01",
    "DOSO_DEFAULT_HW_REV": "rdk-s100p",
    "DOSO_SIGNING_KEY_ID": "release-key-2026-01",
    "DOSO_OPS_JUMP_HOST": "47.103.89.137",
    "DOSO_OPS_JUMP_PORT": "22",
    "DOSO_OPS_JUMP_USER": "admin",
    "DOSO_OPS_JUMP_KEY": "",
    "DOSO_OPS_ROBOT_USER": "sunrise",
    "DOSO_OPS_ROBOT_PASSWORD": "",
    "DOSO_OPS_ROBOT_KEY": "",
    "DOSO_ECS_INSTANCE_ID": "i-uf6hb2phe34p0mt1xfca",
    "DOSO_ECS_REGION": "cn-shanghai",
    "DOSO_ECS_ACCESS_KEY_ID": "",
    "DOSO_ECS_ACCESS_KEY_SECRET": "",
    "DOSO_MQTT_CA_CERT": "",
    "DOSO_MQTT_CA_KEY": "",
    "DOSO_GATEWAY_SIGNING_PUB": "",
    "DOSO_DEFAULT_OWNER_EMAIL": "995632531@qq.com",
    "DOSO_GITHUB_REPO": "Kitjesen/brainstem",
    "DOSO_ANDROID_GITHUB_REPO": "Kitjesen/doso-app",
    "DOSO_GITHUB_TOKEN": "",
}


def load_module_from_path(name: str, path: Path) -> Any:
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {path}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


ops = load_module_from_path("doso_ota_ops", OPS_SCRIPT_PATH)
robot_ops = load_module_from_path("doso_robot_ops", ROBOT_OPS_PATH)
sys.modules["robot_ops"] = robot_ops
provision_ops = load_module_from_path("doso_provision_ops", PROVISION_OPS_PATH)
fleet_ops = load_module_from_path("doso_fleet_ops", FLEET_OPS_PATH)
cloud_ops = load_module_from_path("doso_cloud_ops", CLOUD_OPS_PATH)


def default_config_path() -> Path:
    env_override = os.environ.get("DOSO_OTA_CONSOLE_CONFIG", "").strip()
    if env_override:
        return Path(env_override)
    return Path.home() / ".doso-ota" / "console.env"


def mask_secret(value: str) -> str:
    clean = value.strip()
    if not clean:
        return ""
    if len(clean) <= 8:
        return "••••••"
    return f"{clean[:4]}••••{clean[-4:]}"


def parse_env_file(path: Path) -> dict[str, str]:
    result: dict[str, str] = {}
    if not path.is_file():
        return result
    for raw_line in path.read_text(encoding="utf-8").splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, val = line.split("=", 1)
        key = key.strip()
        val = val.strip()
        if len(val) >= 2 and val[0] == val[-1] and val[0] in ("'", '"'):
            val = val[1:-1]
        if key in CONFIG_KEYS:
            result[key] = val
    return result


def serialize_env_file(values: dict[str, str]) -> bytes:
    lines = [
        "# DOSO OTA Console local configuration (user-private, never commit to git)",
    ]
    for key in CONFIG_KEYS:
        raw = str(values.get(key, "")).replace("\r", "").replace("\n", "")
        if any(ch.isspace() or ch in "#'\"" for ch in raw):
            escaped = raw.replace("\\", "\\\\").replace('"', '\\"')
            lines.append(f'{key}="{escaped}"')
        else:
            lines.append(f"{key}={raw}")
    lines.append("")
    return "\n".join(lines).encode("utf-8")


class ConfigStore:
    """Thread-safe local credential & defaults store outside the repository."""

    def __init__(self, path: Path) -> None:
        self.path = path
        self._lock = threading.Lock()
        self._file_values: dict[str, str] = parse_env_file(path)

    def _effective_unlocked(self) -> dict[str, str]:
        merged = dict(DEFAULT_CONFIG)
        for key in CONFIG_KEYS:
            env_val = os.environ.get(key, "").strip()
            if env_val:
                merged[key] = env_val
        for key, val in self._file_values.items():
            if val != "":
                merged[key] = val
        return merged

    def effective(self) -> dict[str, str]:
        with self._lock:
            return self._effective_unlocked()

    def public_view(self, *, probe_gh_cli: bool = True) -> dict[str, Any]:
        cfg = self.effective()
        token = cfg["DOSO_RELEASE_API_TOKEN"]
        ak_id = cfg["DOSO_OSS_ACCESS_KEY_ID"]
        ak_secret = cfg["DOSO_OSS_ACCESS_KEY_SECRET"]
        robot_pwd = cfg["DOSO_OPS_ROBOT_PASSWORD"]
        ecs_ak_id = cfg["DOSO_ECS_ACCESS_KEY_ID"]
        ecs_ak_sec = cfg["DOSO_ECS_ACCESS_KEY_SECRET"]
        gh_token = cfg["DOSO_GITHUB_TOKEN"]
        gh_auth_source, gh_resolved = cloud_ops.resolve_github_token(
            cfg, allow_subprocess=probe_gh_cli
        )
        jump_key_auto = (Path.home() / ".ssh" / "inovxio_deploy").is_file()
        return {
            "cloudUrl": cfg["DOSO_OTA_CLOUD_URL"],
            "ossBucket": cfg["DOSO_OSS_BUCKET"],
            "ossEndpoint": cfg["DOSO_OSS_ENDPOINT"],
            "defaultModel": cfg["DOSO_DEFAULT_MODEL"],
            "defaultHardwareRevision": cfg["DOSO_DEFAULT_HW_REV"],
            "signingKeyId": cfg["DOSO_SIGNING_KEY_ID"],
            "tokenConfigured": bool(token),
            "tokenPreview": mask_secret(token),
            "ossAkIdConfigured": bool(ak_id),
            "ossAkIdPreview": mask_secret(ak_id),
            "ossAkSecretConfigured": bool(ak_secret),
            "ossAkSecretPreview": mask_secret(ak_secret),
            "ossConfigured": bool(ak_id and ak_secret and cfg["DOSO_OSS_BUCKET"] and cfg["DOSO_OSS_ENDPOINT"]),
            "opsJumpHost": cfg["DOSO_OPS_JUMP_HOST"],
            "opsJumpPort": cfg["DOSO_OPS_JUMP_PORT"],
            "opsJumpUser": cfg["DOSO_OPS_JUMP_USER"],
            "opsJumpKey": cfg["DOSO_OPS_JUMP_KEY"],
            "opsJumpKeyReady": bool(cfg["DOSO_OPS_JUMP_KEY"] or jump_key_auto),
            "opsRobotUser": cfg["DOSO_OPS_ROBOT_USER"],
            "opsRobotKey": cfg["DOSO_OPS_ROBOT_KEY"],
            "opsRobotPasswordConfigured": bool(robot_pwd),
            "opsRobotPasswordPreview": mask_secret(robot_pwd),
            "ecsInstanceId": cfg["DOSO_ECS_INSTANCE_ID"],
            "ecsRegion": cfg["DOSO_ECS_REGION"],
            "ecsAkIdConfigured": bool(ecs_ak_id),
            "ecsAkIdPreview": mask_secret(ecs_ak_id),
            "ecsAkSecretConfigured": bool(ecs_ak_sec),
            "ecsAutoReady": bool(ecs_ak_id and ecs_ak_sec),
            "defaultOwnerEmail": cfg["DOSO_DEFAULT_OWNER_EMAIL"],
            "githubRepo": cfg["DOSO_GITHUB_REPO"],
            "androidGithubRepo": cfg["DOSO_ANDROID_GITHUB_REPO"],
            "githubTokenConfigured": bool(gh_token),
            "githubTokenPreview": mask_secret(gh_token),
            "githubAuthReady": bool(gh_resolved),
            "githubAuthSource": gh_auth_source,
        }

    def update(self, payload: dict[str, Any]) -> dict[str, Any]:
        with self._lock:
            next_vals = dict(self._file_values)
            field_map = {
                "cloudUrl": "DOSO_OTA_CLOUD_URL",
                "ossBucket": "DOSO_OSS_BUCKET",
                "ossEndpoint": "DOSO_OSS_ENDPOINT",
                "defaultModel": "DOSO_DEFAULT_MODEL",
                "defaultHardwareRevision": "DOSO_DEFAULT_HW_REV",
                "signingKeyId": "DOSO_SIGNING_KEY_ID",
                "opsJumpHost": "DOSO_OPS_JUMP_HOST",
                "opsJumpPort": "DOSO_OPS_JUMP_PORT",
                "opsJumpUser": "DOSO_OPS_JUMP_USER",
                "opsJumpKey": "DOSO_OPS_JUMP_KEY",
                "opsRobotUser": "DOSO_OPS_ROBOT_USER",
                "opsRobotKey": "DOSO_OPS_ROBOT_KEY",
                "ecsInstanceId": "DOSO_ECS_INSTANCE_ID",
                "ecsRegion": "DOSO_ECS_REGION",
                "defaultOwnerEmail": "DOSO_DEFAULT_OWNER_EMAIL",
                "githubRepo": "DOSO_GITHUB_REPO",
                "androidGithubRepo": "DOSO_ANDROID_GITHUB_REPO",
            }
            for json_key, env_key in field_map.items():
                if json_key in payload and payload[json_key] is not None:
                    val = str(payload[json_key]).strip()
                    if env_key == "DOSO_OTA_CLOUD_URL":
                        if not val.startswith(("http://", "https://")):
                            raise ops.OpsError("云端地址必须以 http:// 或 https:// 开头")
                        val = val.rstrip("/")
                    if val or env_key in ("DOSO_OPS_JUMP_KEY", "DOSO_OPS_ROBOT_KEY", "DOSO_DEFAULT_OWNER_EMAIL"):
                        next_vals[env_key] = val

            secret_map = {
                "apiToken": ("DOSO_RELEASE_API_TOKEN", "clearApiToken"),
                "ossAccessKeyId": ("DOSO_OSS_ACCESS_KEY_ID", "clearOssCredentials"),
                "ossAccessKeySecret": ("DOSO_OSS_ACCESS_KEY_SECRET", "clearOssCredentials"),
                "opsRobotPassword": ("DOSO_OPS_ROBOT_PASSWORD", "clearOpsRobotPassword"),
                "ecsAccessKeyId": ("DOSO_ECS_ACCESS_KEY_ID", "clearEcsCredentials"),
                "ecsAccessKeySecret": ("DOSO_ECS_ACCESS_KEY_SECRET", "clearEcsCredentials"),
                "githubToken": ("DOSO_GITHUB_TOKEN", "clearGithubToken"),
            }
            for json_key, (env_key, clear_flag) in secret_map.items():
                if payload.get(clear_flag):
                    next_vals[env_key] = ""
                elif json_key in payload and payload[json_key] is not None:
                    val = str(payload[json_key]).strip()
                    if val:
                        next_vals[env_key] = val

            ops.atomic_write_bytes(self.path, serialize_env_file(next_vals))
            if os.name != "nt":
                try:
                    os.chmod(self.path, 0o600)
                except OSError:
                    pass
            self._file_values = next_vals
        return self.public_view()

    def export_bundle(self) -> dict[str, Any]:
        cfg = self.effective()
        return {
            "format": "doso-ota-console-config",
            "version": 1,
            "exportedAtMs": int(time.time() * 1000),
            "config": {key: cfg.get(key, "") for key in CONFIG_KEYS},
        }

    def import_bundle(self, payload: dict[str, Any]) -> dict[str, Any]:
        raw_cfg: dict[str, str] = {}
        if isinstance(payload.get("config"), dict):
            for key, val in payload["config"].items():
                if key in CONFIG_KEYS and val is not None:
                    raw_cfg[key] = str(val).strip()
        elif isinstance(payload.get("envText"), str):
            for raw_line in payload["envText"].splitlines():
                line = raw_line.strip()
                if not line or line.startswith("#") or "=" not in line:
                    continue
                k, v = line.split("=", 1)
                k = k.strip()
                v = v.strip()
                if len(v) >= 2 and v[0] == v[-1] and v[0] in ("'", '"'):
                    v = v[1:-1]
                if k in CONFIG_KEYS:
                    raw_cfg[k] = v
        else:
            for key, val in payload.items():
                if key in CONFIG_KEYS and val is not None:
                    raw_cfg[key] = str(val).strip()

        if not raw_cfg:
            raise ops.OpsError("未检测到有效的配置项")

        if raw_cfg.get("DOSO_OTA_CLOUD_URL"):
            url_val = raw_cfg["DOSO_OTA_CLOUD_URL"]
            if not url_val.startswith(("http://", "https://")):
                raise ops.OpsError("云端地址必须以 http:// 或 https:// 开头")
            raw_cfg["DOSO_OTA_CLOUD_URL"] = url_val.rstrip("/")

        replace_all = bool(payload.get("replaceAll", False))
        imported_keys: list[str] = []
        with self._lock:
            next_vals = {} if replace_all else dict(self._file_values)
            for key in CONFIG_KEYS:
                if key not in raw_cfg:
                    continue
                val = raw_cfg[key]
                if val != "" or replace_all:
                    next_vals[key] = val
                    imported_keys.append(key)
            ops.atomic_write_bytes(self.path, serialize_env_file(next_vals))
            if os.name != "nt":
                try:
                    os.chmod(self.path, 0o600)
                except OSError:
                    pass
            self._file_values = next_vals
        return {
            "importedKeys": imported_keys,
            "config": self.public_view(),
        }


class UploadStore:
    """Temporary local upload area for browser drag-and-drop artifacts."""

    def __init__(self) -> None:
        self._dir_ctx = tempfile.TemporaryDirectory(prefix="doso-ota-console-")
        self.root = Path(self._dir_ctx.name)
        self._lock = threading.Lock()
        self._items: dict[str, dict[str, Any]] = {}
        atexit.register(self.cleanup)

    def cleanup(self) -> None:
        try:
            self._dir_ctx.cleanup()
        except Exception:
            pass

    def sanitize_filename(self, raw_name: str) -> str:
        base = Path(raw_name.replace("\\", "/")).name
        cleaned = re.sub(r"[^A-Za-z0-9._-]+", "_", base).strip(".")
        return cleaned[:120] or "artifact.bin"

    def save_stream(self, stream: Any, content_length: int, filename: str) -> dict[str, Any]:
        if content_length <= 0:
            raise ops.OpsError("上传文件为空")
        if content_length > MAX_UPLOAD_BYTES:
            raise ops.OpsError(f"上传文件超过上限 ({MAX_UPLOAD_BYTES // (1024 * 1024)} MB)")
        safe_name = self.sanitize_filename(filename)
        upload_id = uuid.uuid4().hex
        dest = self.root / f"{upload_id}_{safe_name}"
        import hashlib

        digest = hashlib.sha256()
        remaining = content_length
        written = 0
        with dest.open("wb") as fh:
            while remaining > 0:
                chunk = stream.read(min(UPLOAD_CHUNK_BYTES, remaining))
                if not chunk:
                    break
                fh.write(chunk)
                digest.update(chunk)
                written += len(chunk)
                remaining -= len(chunk)
        if written != content_length:
            dest.unlink(missing_ok=True)
            raise ops.OpsError("上传中断，文件大小不完整")

        record = {
            "uploadId": upload_id,
            "filename": safe_name,
            "path": str(dest),
            "sizeBytes": written,
            "sha256": digest.hexdigest(),
            "createdAtMs": int(time.time() * 1000),
        }
        with self._lock:
            self._items[upload_id] = record
        return {
            "uploadId": upload_id,
            "filename": safe_name,
            "sizeBytes": written,
            "sha256": record["sha256"],
        }

    def resolve_record(self, upload_id: str) -> tuple[Path, str]:
        with self._lock:
            rec = self._items.get(upload_id)
        if not rec:
            raise ops.OpsError("上传文件已失效，请重新选择文件")
        path = Path(rec["path"])
        if not path.is_file():
            raise ops.OpsError("上传文件不存在，请重新选择文件")
        return path, str(rec.get("filename", path.name))

    def resolve(self, upload_id: str) -> Path:
        path, _ = self.resolve_record(upload_id)
        return path


class JobTracker:
    """In-memory tracker of jobs initiated from this console session."""

    def __init__(self, max_items: int = 30) -> None:
        self._lock = threading.Lock()
        self._max_items = max_items
        self._jobs: list[dict[str, Any]] = []

    def record(self, job: dict[str, Any]) -> None:
        job_id = str(job.get("jobId", ""))
        if not job_id:
            return
        with self._lock:
            self._jobs = [j for j in self._jobs if j.get("jobId") != job_id]
            self._jobs.insert(0, dict(job))
            self._jobs = self._jobs[: self._max_items]

    def list_items(self) -> list[dict[str, Any]]:
        with self._lock:
            return [dict(j) for j in self._jobs]


def raw_http_json_with_headers(
    base_url: str,
    method: str,
    path: str,
    token: str | None = None,
    body: dict[str, Any] | None = None,
    timeout_s: int = 20,
) -> tuple[int, Any, dict[str, str]]:
    url = base_url.rstrip("/") + path
    headers = {"Accept": "application/json"}
    data: bytes | None = None
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if body is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(body).encode("utf-8")
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout_s) as resp:
            raw = resp.read()
            parsed = json.loads(raw.decode("utf-8")) if raw else None
            resp_hdrs = {k.lower(): v for k, v in resp.headers.items()}
            return resp.status, parsed, resp_hdrs
    except urllib.error.HTTPError as err:
        raw = err.read()
        try:
            parsed = json.loads(raw.decode("utf-8")) if raw else {"error": f"http_{err.code}"}
        except ValueError:
            parsed = {"error": raw.decode("utf-8", errors="replace") or f"http_{err.code}"}
        resp_hdrs = {k.lower(): v for k, v in err.headers.items()} if err.headers else {}
        return err.code, parsed, resp_hdrs
    except urllib.error.URLError as err:
        raise ops.OpsError(f"无法连接云端服务: {err.reason}") from err
    except (TimeoutError, socket.timeout, http.client.HTTPException, OSError) as err:
        raise ops.OpsError(f"云端请求超时或中断: {err}") from err


def raw_http_json(
    base_url: str,
    method: str,
    path: str,
    token: str | None = None,
    body: dict[str, Any] | None = None,
    timeout_s: int = 20,
) -> tuple[int, Any]:
    st, parsed, _ = raw_http_json_with_headers(
        base_url, method, path, token=token, body=body, timeout_s=timeout_s
    )
    return st, parsed


def _parse_bool_header(val: Any) -> bool | None:
    if isinstance(val, bool):
        return val
    s = str(val or "").strip().lower()
    if s in ("1", "true", "yes"):
        return True
    if s in ("0", "false", "no"):
        return False
    return None


def detect_local_artifacts() -> dict[str, list[dict[str, Any]]]:
    """Probe common local workspace build outputs that actually exist on disk."""
    apks: list[dict[str, Any]] = []
    robot_dirs: list[dict[str, Any]] = []

    workspace_parent = REPO_ROOT.parent
    apk_candidates = [
        ("qa", workspace_parent / "app-workspace" / "doso-app" / "android" / "app" / "build" / "outputs" / "apk" / "qa" / "app-qa.apk"),
        ("prod", workspace_parent / "app-workspace" / "doso-app" / "android" / "app" / "build" / "outputs" / "apk" / "release" / "app-release.apk"),
        ("qa", workspace_parent / "app-workspace" / "doso-app" / "android" / "app" / "build" / "outputs" / "apk" / "debug" / "app-debug.apk"),
    ]
    for channel_hint, candidate in apk_candidates:
        if candidate.is_file():
            st = candidate.stat()
            apks.append(
                {
                    "label": f"{candidate.name}",
                    "channelHint": channel_hint,
                    "path": str(candidate),
                    "sizeBytes": st.st_size,
                    "modifiedAtMs": int(st.st_mtime * 1000),
                }
            )

    dir_candidates = [
        ("brainstem_release", Path("D:/inovxio/brain/brainstem/target/aarch64-unknown-linux-gnu/release/doso-brainstem")),
    ]
    for kind_hint, candidate in dir_candidates:
        if candidate.is_file():
            st = candidate.stat()
            robot_dirs.append(
                {
                    "label": candidate.name,
                    "artifactType": kind_hint,
                    "path": str(candidate),
                    "sizeBytes": st.st_size,
                    "modifiedAtMs": int(st.st_mtime * 1000),
                }
            )

    return {"apks": apks, "robotFiles": robot_dirs}


def inspect_local_path(raw_path: str) -> dict[str, Any]:
    cleaned = raw_path.strip().strip('"').strip("'")
    if not cleaned:
        raise ops.OpsError("路径不能为空")
    p = Path(cleaned)
    if not p.exists():
        return {"exists": False, "path": cleaned}
    if p.is_dir():
        has_brainstem = (p / "bin" / "doso-brainstem").is_file()
        has_policy = (p / "policy.yaml").is_file()
        guessed = "brainstem_release" if has_brainstem else ("policy_package" if has_policy else "component_release")
        file_count = sum(1 for item in p.rglob("*") if item.is_file())
        return {
            "exists": True,
            "isDir": True,
            "isFile": False,
            "path": str(p.resolve()),
            "name": p.name,
            "fileCount": file_count,
            "hasBrainstemBin": has_brainstem,
            "hasPolicyYaml": has_policy,
            "guessedArtifactType": guessed,
        }
    st = p.stat()
    sha256, size_bytes = ops.sha256_file(p)
    return {
        "exists": True,
        "isDir": False,
        "isFile": True,
        "path": str(p.resolve()),
        "name": p.name,
        "sizeBytes": size_bytes,
        "sha256": sha256,
        "modifiedAtMs": int(st.st_mtime * 1000),
    }


def open_native_picker(kind: str) -> dict[str, Any]:
    """Open a local OS file/directory dialog when running on a desktop machine."""
    try:
        import tkinter as tk
        from tkinter import filedialog
    except Exception:
        return {"supported": False, "path": None}

    try:
        root = tk.Tk()
        root.withdraw()
        try:
            root.attributes("-topmost", True)
        except Exception:
            pass
        if kind == "dir":
            chosen = filedialog.askdirectory(title="选择打包目录")
        elif kind == "apk":
            chosen = filedialog.askopenfilename(
                title="选择 Android APK",
                filetypes=[("Android APK", "*.apk"), ("所有文件", "*.*")],
            )
        elif kind == "archive":
            chosen = filedialog.askopenfilename(
                title="选择固件包 (.tar.gz)",
                filetypes=[("压缩包", "*.tar.gz *.tgz"), ("所有文件", "*.*")],
            )
        else:
            chosen = filedialog.askopenfilename(title="选择文件")
        root.destroy()
        return {"supported": True, "path": chosen or None}
    except Exception:
        return {"supported": False, "path": None}


def build_rollout_stages(preset: str, payload: dict[str, Any]) -> list[dict[str, Any]]:
    custom = payload.get("stages")
    if isinstance(custom, list) and custom:
        return custom
    canary_max = int(payload.get("canaryMaxDevices", 1) or 1)
    canary_bake = int(payload.get("canaryBakeSeconds", 1800) or 0)
    prod_bake = int(payload.get("prodBakeSeconds", 3600) or 0)
    if preset == "fast":
        return [
            {
                "name": "canary",
                "ring": "canary",
                "percent": 100,
                "maxDevices": canary_max,
                "bakeSeconds": canary_bake,
                "autoPromote": False,
            },
            {
                "name": "prod-100",
                "ring": "prod",
                "percent": 100,
                "bakeSeconds": 0,
                "autoPromote": False,
            },
        ]
    return [
        {
            "name": "canary",
            "ring": "canary",
            "percent": 100,
            "maxDevices": canary_max,
            "bakeSeconds": canary_bake,
            "autoPromote": False,
        },
        {
            "name": "prod-10",
            "ring": "prod",
            "percent": 10,
            "bakeSeconds": prod_bake,
            "autoPromote": False,
        },
        {
            "name": "prod-100",
            "ring": "prod",
            "percent": 100,
            "bakeSeconds": 0,
            "autoPromote": False,
        },
    ]


class ConsoleContext:
    def __init__(self, config_store: ConfigStore, allow_remote: bool = False) -> None:
        self.config_store = config_store
        self.uploads = UploadStore()
        self.jobs = JobTracker()
        self.allow_remote = allow_remote
        self._cache_lock = threading.Lock()
        self._swas_cache: tuple[float, dict[str, Any]] | None = None
        self._swas_refreshing = False
        self._android_cache: tuple[float, dict[str, Any]] | None = None
        self._android_refreshing = False
        self._overview_cache: tuple[float, dict[str, Any]] | None = None
        self._overview_refreshing = False

    def invalidate_caches(self) -> None:
        with self._cache_lock:
            self._swas_cache = None
            self._android_cache = None
            self._overview_cache = None

    def invalidate_overview_cache(self) -> None:
        with self._cache_lock:
            self._android_cache = None
            self._overview_cache = None

    def _trigger_android_refresh_async(self, cfg: dict[str, str]) -> None:
        with self._cache_lock:
            if self._android_refreshing:
                return
            self._android_refreshing = True

        base_url = cfg["DOSO_OTA_CLOUD_URL"]

        def _worker() -> None:
            fresh_android: dict[str, Any] = {ch: None for ch in ANDROID_CHANNELS}
            try:
                def _fetch_ch(ch: str) -> tuple[str, Any]:
                    try:
                        st_a, body_a = raw_http_json(
                            base_url,
                            "GET",
                            f"/v1/apps/android/latest?channel={urllib.parse.quote(ch)}&version_code=0",
                            token=None,
                            timeout_s=10,
                        )
                        return ch, (body_a if st_a == 200 else None)
                    except ops.OpsError:
                        return ch, None

                with ThreadPoolExecutor(max_workers=len(ANDROID_CHANNELS)) as pool:
                    for ch, val in pool.map(_fetch_ch, ANDROID_CHANNELS):
                        fresh_android[ch] = val
            finally:
                with self._cache_lock:
                    self._android_cache = (time.monotonic(), fresh_android)
                    self._android_refreshing = False

        threading.Thread(target=_worker, daemon=True).start()

    def _trigger_overview_refresh_async(self) -> None:
        with self._cache_lock:
            if self._overview_refreshing:
                return
            self._overview_refreshing = True

        def _worker() -> None:
            try:
                self.get_overview(force=False, light=True, fast=False)
            except Exception:
                pass
            finally:
                with self._cache_lock:
                    self._overview_refreshing = False

        threading.Thread(target=_worker, daemon=True).start()

    def _trigger_swas_refresh_async(self, cfg: dict[str, str]) -> None:
        with self._cache_lock:
            if self._swas_refreshing:
                return
            self._swas_refreshing = True

        def _worker() -> None:
            try:
                snap = fleet_ops.fetch_swas_fleet_snapshot(cfg)
            except Exception as exc:
                snap = {"available": False, "error": str(exc), "inventory": [], "tunnelPorts": []}
            with self._cache_lock:
                self._swas_cache = (time.monotonic(), snap)
                self._swas_refreshing = False

        threading.Thread(target=_worker, daemon=True).start()

    def warmup_background(self) -> None:
        """Pre-warm slow SSH/HTTP probes on server startup without blocking HTTP boot."""
        cfg = self.config_store.effective()
        cloud_ops.resolve_github_token(cfg, allow_subprocess=False)
        if os.environ.get("DOSO_OTA_CONSOLE_DISABLE_SWAS", "").strip() != "1":
            self._trigger_swas_refresh_async(cfg)
        self._trigger_android_refresh_async(cfg)
        self._trigger_overview_refresh_async()

    def _get_swas_snapshot_nonblocking(self, cfg: dict[str, str]) -> tuple[dict[str, Any] | None, bool]:
        now = time.monotonic()
        with self._cache_lock:
            cached = self._swas_cache
            refreshing = self._swas_refreshing
        if cached and (now - cached[0]) < 30.0:
            return cached[1], False
        self._trigger_swas_refresh_async(cfg)
        return (cached[1] if cached else None), True

    def _get_swas_snapshot_cached(self, cfg: dict[str, str], force: bool = False) -> dict[str, Any]:
        now = time.monotonic()
        if not force:
            with self._cache_lock:
                if self._swas_cache and (now - self._swas_cache[0]) < 30.0:
                    return self._swas_cache[1]
        snap = fleet_ops.fetch_swas_fleet_snapshot(cfg)
        with self._cache_lock:
            self._swas_cache = (time.monotonic(), snap)
        return snap

    def _require_token(self, cfg: dict[str, str]) -> str:
        token = cfg.get("DOSO_RELEASE_API_TOKEN", "").strip()
        if not token:
            raise ops.OpsError("请先在「云端配置」填入发布接口令牌")
        return token

    def check_health(self) -> dict[str, Any]:
        cfg = self.config_store.effective()
        base_url = cfg["DOSO_OTA_CLOUD_URL"]
        token = cfg["DOSO_RELEASE_API_TOKEN"]
        res: dict[str, Any] = {
            "cloudUrl": base_url,
            "cloudReachable": False,
            "cloudService": None,
            "cloudVersion": None,
            "rolloutAutoDispatch": None,
            "tokenConfigured": bool(token),
            "ossConfigured": bool(cfg["DOSO_OSS_ACCESS_KEY_ID"] and cfg["DOSO_OSS_ACCESS_KEY_SECRET"]),
            "authOk": False,
            "releasesApiReady": False,
            "error": None,
        }
        try:
            st, body = raw_http_json(base_url, "GET", "/health", timeout_s=10)
            if st == 200 and isinstance(body, dict):
                res["cloudReachable"] = True
                res["cloudService"] = body.get("service")
                res["cloudVersion"] = body.get("version")
                if "rolloutAutoDispatch" in body:
                    res["rolloutAutoDispatch"] = bool(body["rolloutAutoDispatch"])
            else:
                res["error"] = f"健康检查异常 (HTTP {st})"
                return res
        except ops.OpsError as exc:
            res["error"] = str(exc)
            return res

        if not token:
            res["error"] = "未配置访问令牌"
            return res

        def _probe(path: str) -> tuple[int | None, str | None]:
            try:
                st_p, _ = raw_http_json(base_url, "GET", path, token=token, timeout_s=10)
                return st_p, None
            except ops.OpsError as exc:
                return None, str(exc)

        with ThreadPoolExecutor(max_workers=2) as pool:
            f_dev = pool.submit(_probe, "/v1/devices/status")
            f_rel = pool.submit(_probe, "/v1/releases")
            st_dev, err_dev = f_dev.result()
            st_rel, _ = f_rel.result()

        if err_dev:
            res["error"] = err_dev
            return res
        if st_dev == 200:
            res["authOk"] = True
        elif st_dev == 401:
            res["error"] = "访问令牌无效"
            return res
        else:
            res["error"] = f"设备接口返回 HTTP {st_dev}"
        res["releasesApiReady"] = st_rel == 200
        return res

    def get_overview(self, *, force: bool = False, light: bool = False, fast: bool = False) -> dict[str, Any]:
        cfg = self.config_store.effective()
        base_url = cfg["DOSO_OTA_CLOUD_URL"]
        token = cfg["DOSO_RELEASE_API_TOKEN"]
        disable_swas = os.environ.get("DOSO_OTA_CONSOLE_DISABLE_SWAS", "").strip() == "1"

        if fast and not force:
            now = time.monotonic()
            with self._cache_lock:
                ov_entry = self._overview_cache
                and_entry = self._android_cache
                swas_entry = self._swas_cache
            if ov_entry and (now - ov_entry[0]) < 90.0:
                cached = dict(ov_entry[1])
                cached["config"] = self.config_store.public_view(probe_gh_cli=False)
                if and_entry:
                    cached["android"] = dict(and_entry[1])
                    cached["androidPending"] = False
                else:
                    self._trigger_android_refresh_async(cfg)
                    cached["androidPending"] = True
                if not disable_swas:
                    swas_snap, swas_pending = self._get_swas_snapshot_nonblocking(cfg)
                    cached["swasPending"] = swas_pending
                    if swas_snap is not None:
                        unified = fleet_ops.build_unified_fleet(
                            registered_devices=cached.get("registeredDevices", []),
                            ota_statuses=cached.get("devices", []),
                            jobs=cached.get("jobs", []),
                            releases=cached.get("releases", []),
                            swas_snapshot=swas_snap,
                        )
                        cached["fleet"] = unified["fleet"]
                        cached["fleetSummary"] = unified["summary"]
                        cached["tunnelPorts"] = unified["tunnelPorts"]
                else:
                    cached["swasPending"] = False
                if (now - ov_entry[0]) > 10.0:
                    self._trigger_overview_refresh_async()
                return cached

        out: dict[str, Any] = {
            "config": self.config_store.public_view(probe_gh_cli=False),
            "cloudReachable": False,
            "authOk": False,
            "releasesApiReady": False,
            "rolloutAutoDispatch": None,
            "swasPending": False,
            "androidPending": False,
            "devices": [],
            "registeredDevices": [],
            "fleet": [],
            "fleetSummary": {},
            "tunnelPorts": [],
            "releases": [],
            "rollouts": [],
            "android": {ch: None for ch in ANDROID_CHANNELS},
            "trackedJobs": [],
            "jobs": [],
            "warnings": [],
        }

        def _safe_get(path: str, use_token: bool = False, timeout_s: int = 12) -> tuple[int | None, Any, str | None]:
            try:
                st, body = raw_http_json(
                    base_url,
                    "GET",
                    path,
                    token=token if use_token else None,
                    timeout_s=timeout_s,
                )
                return st, body, None
            except ops.OpsError as exc:
                return None, None, str(exc)

        def _safe_get_hdrs(
            path: str, use_token: bool = False, timeout_s: int = 12
        ) -> tuple[int | None, Any, dict[str, str], str | None]:
            try:
                st, body, hdrs = raw_http_json_with_headers(
                    base_url,
                    "GET",
                    path,
                    token=token if use_token else None,
                    timeout_s=timeout_s,
                )
                return st, body, hdrs, None
            except ops.OpsError as exc:
                return None, None, {}, str(exc)

        cached_android: dict[str, Any] | None = None
        if not force:
            with self._cache_lock:
                if self._android_cache and (time.monotonic() - self._android_cache[0]) < 60.0:
                    cached_android = self._android_cache[1]

        tracked_list = self.jobs.list_items()
        http_timeout = 10 if fast else 12
        swas_fast_snap: dict[str, Any] | None = None
        swas_pending = False
        if fast and not disable_swas:
            swas_fast_snap, swas_pending = self._get_swas_snapshot_nonblocking(cfg)
            out["swasPending"] = swas_pending

        defer_android = fast and cached_android is None
        if defer_android:
            out["androidPending"] = True
            self._trigger_android_refresh_async(cfg)

        with ThreadPoolExecutor(max_workers=10) as pool:
            f_health = pool.submit(_safe_get, "/health", False, 8 if fast else 10)
            f_android = (
                {}
                if (cached_android is not None or defer_android)
                else {
                    ch: pool.submit(
                        _safe_get,
                        f"/v1/apps/android/latest?channel={urllib.parse.quote(ch)}&version_code=0",
                        False,
                        8,
                    )
                    for ch in ANDROID_CHANNELS
                }
            )
            f_dev = pool.submit(_safe_get, "/v1/devices/status", True, http_timeout) if token else None
            f_reg = pool.submit(_safe_get, "/v1/devices", True, http_timeout) if token else None
            f_rel = pool.submit(_safe_get, "/v1/releases", True, http_timeout) if token else None
            f_ro = pool.submit(_safe_get_hdrs, "/v1/rollouts", True, http_timeout) if token else None
            f_jobs_all = pool.submit(_safe_get, "/v1/jobs?limit=100", True, http_timeout) if token else None
            f_swas = (
                pool.submit(self._get_swas_snapshot_cached, cfg, force and not light)
                if (not disable_swas and not fast)
                else None
            )
            f_jobs = [
                (
                    tracked,
                    pool.submit(
                        _safe_get,
                        f"/v1/devices/{urllib.parse.quote(str(tracked['deviceId']))}/firmware/jobs/{urllib.parse.quote(str(tracked['jobId']))}",
                        True,
                        8,
                    ),
                )
                for tracked in tracked_list
                if token and tracked.get("deviceId") and tracked.get("jobId")
            ]

            st_h, body_h, err_h = f_health.result()
            out["cloudReachable"] = st_h == 200
            if st_h == 200 and isinstance(body_h, dict) and "rolloutAutoDispatch" in body_h:
                out["rolloutAutoDispatch"] = bool(body_h["rolloutAutoDispatch"])
            if err_h:
                out["warnings"].append(err_h)
                swas_snap = swas_fast_snap if fast else (f_swas.result() if f_swas is not None else None)
                unified = fleet_ops.build_unified_fleet(
                    registered_devices=[], ota_statuses=[], jobs=[], releases=[], swas_snapshot=swas_snap
                )
                out["fleet"] = unified["fleet"]
                out["fleetSummary"] = unified["summary"]
                out["tunnelPorts"] = unified["tunnelPorts"]
                return out

            if cached_android is not None:
                out["android"] = dict(cached_android)
            elif not defer_android:
                fresh_android: dict[str, Any] = {}
                for ch, fut in f_android.items():
                    st_a, body_a, _ = fut.result()
                    fresh_android[ch] = body_a if st_a == 200 else None
                out["android"] = fresh_android
                with self._cache_lock:
                    self._android_cache = (time.monotonic(), dict(fresh_android))

            if not token:
                swas_snap = swas_fast_snap if fast else (f_swas.result() if f_swas is not None else None)
                unified = fleet_ops.build_unified_fleet(
                    registered_devices=[], ota_statuses=[], jobs=[], releases=[], swas_snapshot=swas_snap
                )
                out["fleet"] = unified["fleet"]
                out["fleetSummary"] = unified["summary"]
                out["tunnelPorts"] = unified["tunnelPorts"]
                return out

            st_d, body_d, err_d = f_dev.result()  # type: ignore[union-attr]
            if err_d:
                out["warnings"].append(err_d)
            elif st_d == 200 and isinstance(body_d, list):
                out["authOk"] = True
                out["devices"] = body_d
            elif st_d == 401:
                out["warnings"].append("访问令牌无效")
                return out
            else:
                out["warnings"].append(f"读取设备状态失败 (HTTP {st_d})")

            st_reg, body_reg, _ = f_reg.result()  # type: ignore[union-attr]
            if st_reg == 200 and isinstance(body_reg, list):
                out["registeredDevices"] = body_reg

            st_r, body_r, err_r = f_rel.result()  # type: ignore[union-attr]
            if err_r:
                out["warnings"].append(err_r)
            elif st_r == 200 and isinstance(body_r, list):
                out["releasesApiReady"] = True
                out["releases"] = body_r
            elif st_r == 404:
                out["releasesApiReady"] = False
                if out["devices"]:
                    first_dev = out["devices"][0].get("deviceId")
                    if first_dev:
                        st_dr, body_dr, _ = _safe_get(
                            f"/v1/devices/{urllib.parse.quote(str(first_dev))}/firmware/releases",
                            True,
                            10,
                        )
                        if st_dr == 200 and isinstance(body_dr, list):
                            out["releases"] = body_dr
            else:
                out["warnings"].append(f"读取版本库失败 (HTTP {st_r})")

            st_ro, body_ro, hdrs_ro, _ = f_ro.result()  # type: ignore[union-attr]
            if st_ro == 200:
                if isinstance(body_ro, list):
                    out["rollouts"] = body_ro
                elif isinstance(body_ro, dict):
                    if isinstance(body_ro.get("rollouts"), list):
                        out["rollouts"] = body_ro["rollouts"]
                    if "rolloutAutoDispatch" in body_ro:
                        out["rolloutAutoDispatch"] = bool(body_ro["rolloutAutoDispatch"])
                hdr_flag = _parse_bool_header(hdrs_ro.get("x-rollout-auto-dispatch"))
                if hdr_flag is not None and out["rolloutAutoDispatch"] is None:
                    out["rolloutAutoDispatch"] = hdr_flag

            cloud_jobs: list[dict[str, Any]] = []
            if f_jobs_all is not None:
                st_ja, body_ja, _ = f_jobs_all.result()
                if st_ja == 200 and isinstance(body_ja, list):
                    cloud_jobs = body_ja

            refreshed_jobs: list[dict[str, Any]] = []
            for tracked, fut in f_jobs:
                st_j, body_j, _ = fut.result()
                if st_j == 200 and isinstance(body_j, dict):
                    self.jobs.record(body_j)
                    refreshed_jobs.append(body_j)
                else:
                    refreshed_jobs.append(tracked)

            # Merge persisted cloud jobs + session-tracked jobs by jobId
            merged_jobs_map: dict[str, dict[str, Any]] = {}
            for item in cloud_jobs:
                jid = str(item.get("jobId") or "")
                if jid:
                    merged_jobs_map[jid] = item
            for item in refreshed_jobs:
                jid = str(item.get("jobId") or "")
                if jid:
                    merged_jobs_map[jid] = {**merged_jobs_map.get(jid, {}), **item}
            merged_jobs = sorted(
                merged_jobs_map.values(),
                key=lambda x: max(int(x.get("updatedAtMs") or 0), int(x.get("createdAtMs") or 0)),
                reverse=True,
            )
            out["jobs"] = merged_jobs
            out["trackedJobs"] = [
                j for j in merged_jobs if str(j.get("phase") or "") in fleet_ops.ACTIVE_JOB_PHASES
            ][:20] or refreshed_jobs

            swas_snap = swas_fast_snap if fast else (f_swas.result() if f_swas is not None else None)
            unified = fleet_ops.build_unified_fleet(
                registered_devices=out["registeredDevices"],
                ota_statuses=out["devices"],
                jobs=merged_jobs,
                releases=out["releases"],
                swas_snapshot=swas_snap,
            )
            out["fleet"] = unified["fleet"]
            out["fleetSummary"] = unified["summary"]
            out["tunnelPorts"] = unified["tunnelPorts"]
        if out.get("cloudReachable") and out.get("authOk"):
            with self._cache_lock:
                self._overview_cache = (time.monotonic(), dict(out))
        return out

    def get_preflight_summary(self, device_ids: list[str]) -> dict[str, Any]:
        """Compute live preflight safety summary for target devices using enriched heartbeat + cloud jobs."""
        cfg = self.config_store.effective()
        token = self._require_token(cfg)
        base_url = cfg["DOSO_OTA_CLOUD_URL"]
        clean_ids = [ops.validate_device_id(str(d).strip()) for d in device_ids if str(d).strip()]
        if not clean_ids:
            raise fleet_ops.FleetOpsError("请至少选择 1 台机器狗")

        def _fetch(path: str) -> tuple[int | None, Any, str | None]:
            try:
                st, body = raw_http_json(base_url, "GET", path, token=token, timeout_s=8)
                return st, body, None
            except Exception as exc:
                return None, None, str(exc)

        with ThreadPoolExecutor(max_workers=2) as pool:
            f_st = pool.submit(_fetch, "/v1/devices/status")
            f_jb = pool.submit(_fetch, "/v1/jobs?limit=100")
            st_code, statuses, st_err = f_st.result()
            jb_code, jobs, jb_err = f_jb.result()

        if st_err or st_code != 200 or not isinstance(statuses, list):
            detail = st_err or f"HTTP {st_code}"
            raise fleet_ops.FleetOpsError(f"无法读取设备安全状态 ({detail})")
        if jb_err or (jb_code not in (200, 404)):
            detail = jb_err or f"HTTP {jb_code}"
            raise fleet_ops.FleetOpsError(f"无法读取升级任务状态 ({detail})")
        if jb_code != 200 or not isinstance(jobs, list):
            jobs = []

        st_by_id = {
            str(s["deviceId"]): s for s in (statuses if isinstance(statuses, list) else []) if isinstance(s, dict) and s.get("deviceId")
        }
        jobs_by_id: dict[str, list[dict[str, Any]]] = {}
        for j in (jobs if isinstance(jobs, list) else []):
            if isinstance(j, dict) and j.get("deviceId"):
                jobs_by_id.setdefault(str(j["deviceId"]), []).append(j)
        for dev_jobs in jobs_by_id.values():
            dev_jobs.sort(
                key=lambda x: max(int(x.get("updatedAtMs") or 0), int(x.get("createdAtMs") or 0)),
                reverse=True,
            )

        items: list[dict[str, Any]] = []
        blocked_count = 0
        warn_count = 0
        ready_count = 0
        for did in clean_ids:
            st = st_by_id.get(did)
            dev_jobs = jobs_by_id.get(did, [])
            latest_job = dev_jobs[0] if dev_jobs else None
            active_job = next((j for j in dev_jobs if str(j.get("phase") or "") in fleet_ops.ACTIVE_JOB_PHASES), None)
            ota_age = (st or {}).get("lastSeenAgeMs")
            ota_online = isinstance(ota_age, (int, float)) and ota_age <= 120_000
            pf = fleet_ops.evaluate_device_preflight(
                {
                    "deviceId": did,
                    "otaOnline": ota_online,
                    "otaStatus": st,
                    "safety": (st or {}).get("safety") if isinstance((st or {}).get("safety"), dict) else None,
                    "localJob": (st or {}).get("localJob") if isinstance((st or {}).get("localJob"), dict) else None,
                    "latestJob": latest_job,
                    "activeJob": active_job,
                }
            )
            if pf["status"] == "blocked":
                blocked_count += 1
            elif pf["status"] == "warn":
                warn_count += 1
            else:
                ready_count += 1
            items.append(
                {
                    "deviceId": did,
                    "firmwareVersion": (st or {}).get("firmwareVersion"),
                    "agentVersion": (st or {}).get("agentVersion"),
                    "agentGitSha": (st or {}).get("agentGitSha"),
                    "preflight": pf,
                }
            )
        return {
            "devices": items,
            "blockedCount": blocked_count,
            "warnCount": warn_count,
            "readyCount": ready_count,
            "unsafeCount": blocked_count,
        }

    def publish_robot_release(self, payload: dict[str, Any]) -> dict[str, Any]:
        cfg = self.config_store.effective()
        artifact_type = str(payload.get("artifactType", "brainstem_release")).strip()
        if artifact_type not in ops.ALLOWED_PACKAGE_TYPES:
            raise ops.OpsError(f"不支持的版本类型: {artifact_type}")

        release_id = ops.validate_release_id(str(payload.get("releaseId", "")))
        version = ops.validate_semver(str(payload.get("version", "")))
        sequence = int(payload.get("sequence", 0))
        if sequence <= 0:
            raise ops.OpsError("版本序号必须大于 0")
        channel = str(payload.get("channel", "qa")).strip()
        if channel not in ops.ALLOWED_CHANNELS:
            raise ops.OpsError(f"不支持的发布渠道: {channel}")

        policy_slot = str(payload.get("policySlot", "") or "").strip() or None
        component = str(payload.get("component", "") or "").strip() or None
        source_mode = str(payload.get("sourceMode", "upload")).strip()
        dry_run = bool(payload.get("dryRun", False))
        skip_upload = bool(payload.get("skipUpload", False))
        overwrite = bool(payload.get("overwrite", False))
        dispatch_mode = str(payload.get("dispatchMode", "none")).strip()
        device_id = str(payload.get("deviceId", "") or "").strip()
        rollout_id = str(payload.get("rolloutId", "") or "").strip()

        if dispatch_mode == "device" and not device_id:
            raise ops.OpsError("请选择目标机器狗")
        if dispatch_mode == "rollout" and not rollout_id:
            rollout_id = f"ro-{release_id}"

        object_key = str(payload.get("objectKey", "") or "").strip().lstrip("/")
        if not object_key:
            object_key = ops.default_robot_object_key(
                artifact_type,
                channel,
                release_id,
                policy_slot=policy_slot,
                component=component,
            )

        steps: list[dict[str, Any]] = []
        tmp_ctx = tempfile.TemporaryDirectory(prefix="doso-ota-pkg-")
        try:
            package_meta: dict[str, Any] | None = None
            if source_mode == "local_dir":
                local_path = Path(str(payload.get("localPath", "")).strip().strip('"').strip("'"))
                if not local_path.is_dir():
                    raise ops.OpsError(f"打包目录不存在: {local_path}")
                tar_path = Path(tmp_ctx.name) / f"{release_id}.tar.gz"
                package_meta = ops.build_package(local_path, tar_path, artifact_type, component)
                artifact_path = tar_path
                steps.append(
                    {
                        "step": "package",
                        "status": "ok",
                        "detail": f"已打包 {package_meta['fileCount']} 个文件 ({package_meta['sizeBytes']} B)",
                    }
                )
            elif source_mode == "local_file":
                local_path = Path(str(payload.get("localPath", "")).strip().strip('"').strip("'"))
                if not local_path.is_file():
                    raise ops.OpsError(f"本地文件不存在: {local_path}")
                if local_path.name == "doso-brainstem" and artifact_type == "brainstem_release":
                    stage_dir = Path(tmp_ctx.name) / "stage"
                    bin_dir = stage_dir / "bin"
                    bin_dir.mkdir(parents=True, exist_ok=True)
                    import shutil

                    shutil.copy2(local_path, bin_dir / "doso-brainstem")
                    tar_path = Path(tmp_ctx.name) / f"{release_id}.tar.gz"
                    package_meta = ops.build_package(stage_dir, tar_path, artifact_type, component)
                    artifact_path = tar_path
                    steps.append(
                        {
                            "step": "package",
                            "status": "ok",
                            "detail": f"已自动封装固件包 ({package_meta['sizeBytes']} B)",
                        }
                    )
                else:
                    artifact_path = local_path
                    steps.append({"step": "package", "status": "skipped", "detail": "使用已有压缩包"})
            elif source_mode == "upload":
                upload_id = str(payload.get("uploadId", "")).strip()
                uploaded_path, orig_name = self.uploads.resolve_record(upload_id)
                if orig_name == "doso-brainstem" and artifact_type == "brainstem_release":
                    stage_dir = Path(tmp_ctx.name) / "stage"
                    bin_dir = stage_dir / "bin"
                    bin_dir.mkdir(parents=True, exist_ok=True)
                    import shutil

                    shutil.copy2(uploaded_path, bin_dir / "doso-brainstem")
                    tar_path = Path(tmp_ctx.name) / f"{release_id}.tar.gz"
                    package_meta = ops.build_package(stage_dir, tar_path, artifact_type, component)
                    artifact_path = tar_path
                    steps.append(
                        {
                            "step": "package",
                            "status": "ok",
                            "detail": f"已自动封装固件包 ({package_meta['sizeBytes']} B)",
                        }
                    )
                else:
                    artifact_path = uploaded_path
                    steps.append({"step": "package", "status": "skipped", "detail": "使用已上传压缩包"})
            elif source_mode == "github":
                gh_repo = str(payload.get("githubRepo") or cfg["DOSO_GITHUB_REPO"]).strip()
                gh_asset_id = int(payload.get("githubAssetId") or 0)
                gh_asset_name = str(payload.get("githubAssetName") or f"{release_id}.tar.gz").strip()
                gh_asset_sha = str(payload.get("githubAssetSha256") or "").strip()
                safe_asset = re.sub(r"[^A-Za-z0-9._-]+", "_", Path(gh_asset_name).name) or f"{release_id}.tar.gz"
                dest_tar = Path(tmp_ctx.name) / safe_asset
                dl_meta = cloud_ops.download_github_release_asset(
                    cfg,
                    gh_repo,
                    gh_asset_id,
                    dest_tar,
                    expected_sha256=gh_asset_sha,
                )
                artifact_path = dest_tar
                steps.append(
                    {
                        "step": "download",
                        "status": "ok",
                        "detail": f"GitHub 拉取 {safe_asset} ({dl_meta['sizeBytes']} B)",
                    }
                )
            else:
                raise ops.OpsError(f"不支持的文件来源: {source_mode}")

            tpl_args = argparse.Namespace(
                release_id=release_id,
                version=version,
                sequence=sequence,
                channel=channel,
                artifact_type=artifact_type,
                object_key=object_key,
                bundle_spec=None,
                delta_object_key=str(payload.get("deltaObjectKey", "") or "").strip() or None,
                artifact=artifact_path,
                size_bytes=None,
                sha256=None,
                model=str(payload.get("model") or cfg["DOSO_DEFAULT_MODEL"]).strip(),
                hardware_revision=str(payload.get("hardwareRevision") or cfg["DOSO_DEFAULT_HW_REV"]).strip(),
                min_bootloader=str(payload.get("minBootloader") or "1.0.0").strip(),
                min_brainstem=str(payload.get("minBrainstem") or "0.0.1").strip(),
                min_battery=int(payload.get("minBattery", 20)),
                min_app_version=str(payload.get("minAppVersion", "") or "").strip() or None,
                health_timeout_ms=int(payload.get("healthTimeoutMs", 30000)),
                manifest_ttl_seconds=int(payload.get("manifestTtlSeconds", 1800)),
                key_id=str(payload.get("keyId") or cfg["DOSO_SIGNING_KEY_ID"]).strip(),
                policy_slot=policy_slot,
                shadow_frames=int(payload.get("shadowFrames", 50)),
                no_activate=not bool(payload.get("activate", True)),
                component=component,
                systemd_unit=str(payload.get("systemdUnit", "") or "").strip() or None,
                health_url=str(payload.get("healthUrl", "") or "").strip() or None,
                requires=payload.get("requires") or None,
                changelog=str(payload.get("changelog", "") or "").strip() or None,
            )
            template = ops.render_template(tpl_args)

            sync_gh = (
                bool(payload["syncGithubRelease"])
                if "syncGithubRelease" in payload
                else (source_mode != "github")
            )
            gh_release_repo = str(payload.get("githubReleaseRepo") or "").strip()
            gh_skip_detail = "来自 GitHub 导入" if source_mode == "github" and "syncGithubRelease" not in payload else "未启用"
            manifest_obj = template["manifest"]
            gh_spec = (
                ops.build_robot_github_release_spec(
                    artifact_type=artifact_type,
                    release_id=release_id,
                    version=version,
                    sequence=sequence,
                    channel=channel,
                    artifact_sha256=manifest_obj["artifactSha256"],
                    artifact_size_bytes=int(manifest_obj["artifactSizeBytes"]),
                    object_key=object_key,
                    model=tpl_args.model,
                    hardware_revision=tpl_args.hardware_revision,
                    component=component,
                    policy_slot=policy_slot,
                    changelog=str(payload.get("changelog", "") or ""),
                    repo=gh_release_repo,
                )
                if sync_gh
                else None
            )

            upload_result: dict[str, Any] | None = None
            if not skip_upload:
                upload_result = ops.upload_to_oss(
                    file_path=artifact_path,
                    object_key=object_key,
                    bucket=cfg["DOSO_OSS_BUCKET"],
                    endpoint=cfg["DOSO_OSS_ENDPOINT"],
                    content_type="application/gzip",
                    overwrite=overwrite,
                    dry_run=dry_run,
                    ak_id=cfg["DOSO_OSS_ACCESS_KEY_ID"],
                    ak_secret=cfg["DOSO_OSS_ACCESS_KEY_SECRET"],
                )
                steps.append(
                    {
                        "step": "upload",
                        "status": "dry_run" if dry_run else "ok",
                        "detail": object_key,
                    }
                )
            else:
                steps.append({"step": "upload", "status": "skipped", "detail": "跳过对象上传"})

            if dry_run:
                gh_preview = self._sync_github_release_step(
                    cfg,
                    gh_spec,
                    asset_path=artifact_path,
                    overwrite=overwrite,
                    dry_run=True,
                    steps=steps,
                    skip_detail=gh_skip_detail,
                )
                return {
                    "dryRun": True,
                    "releaseId": release_id,
                    "objectKey": object_key,
                    "steps": steps,
                    "package": package_meta,
                    "upload": upload_result,
                    "template": template,
                    "githubRelease": gh_preview,
                }

            token = self._require_token(cfg)
            base_url = cfg["DOSO_OTA_CLOUD_URL"]
            reg_status, registered = ops.api_call(base_url, "POST", "/v1/releases", token, body=template)
            steps.append(
                {
                    "step": "register",
                    "status": "ok",
                    "detail": f"云端登记成功 (HTTP {reg_status})",
                }
            )
            gh_result = self._sync_github_release_step(
                cfg,
                gh_spec,
                asset_path=artifact_path,
                overwrite=overwrite,
                dry_run=False,
                steps=steps,
                skip_detail=gh_skip_detail,
            )

            result: dict[str, Any] = {
                "dryRun": False,
                "releaseId": release_id,
                "objectKey": object_key,
                "steps": steps,
                "package": package_meta,
                "upload": upload_result,
                "registerStatus": reg_status,
                "release": registered,
                "githubRelease": gh_result,
            }

            if dispatch_mode == "device":
                dev_clean = ops.validate_device_id(device_id)
                idem = f"console-{release_id}-{dev_clean}-{int(time.time())}"
                _, job = ops.api_call(
                    base_url,
                    "POST",
                    f"/v1/devices/{urllib.parse.quote(dev_clean)}/firmware/jobs",
                    token,
                    body={"releaseId": release_id, "idempotencyKey": idem},
                )
                self.jobs.record(job)
                result["job"] = job
                steps.append({"step": "dispatch", "status": "ok", "detail": f"已下发至 {dev_clean}"})
            elif dispatch_mode == "rollout":
                ro_payload: dict[str, Any] = {
                    "rolloutId": rollout_id,
                    "releaseId": release_id,
                    "targetModel": tpl_args.model,
                    "targetHardwareRevision": tpl_args.hardware_revision,
                    "stages": build_rollout_stages(str(payload.get("rolloutPreset", "standard")), payload),
                    "circuitBreaker": {
                        "maxFailureCount": int(payload.get("maxFailureCount", 1)),
                        "maxFailureRate": float(payload.get("maxFailureRate", 0.05)),
                    },
                }
                _, rollout = ops.api_call(base_url, "POST", "/v1/rollouts", token, body=ro_payload)
                result["rollout"] = rollout
                steps.append({"step": "dispatch", "status": "ok", "detail": f"已创建灰度 {rollout_id}"})

            return result
        finally:
            tmp_ctx.cleanup()

    def _sync_github_release_step(
        self,
        cfg: dict[str, str],
        spec: dict[str, Any] | None,
        *,
        asset_path: Path,
        overwrite: bool,
        dry_run: bool,
        steps: list[dict[str, Any]],
        skip_detail: str = "未启用",
    ) -> dict[str, Any]:
        if spec is None:
            steps.append({"step": "github", "status": "skipped", "detail": skip_detail})
            return {"skipped": True}
        token = "" if dry_run else cloud_ops.resolve_github_token(cfg)[1]
        gh_res = ops.sync_github_release(
            repo=spec["repo"],
            tag_name=spec["tagName"],
            title=spec["title"],
            body=spec["body"],
            asset_path=asset_path,
            asset_name=spec["assetName"],
            content_type=spec["contentType"],
            prerelease=bool(spec["prerelease"]),
            overwrite=overwrite,
            dry_run=dry_run,
            token=token,
        )
        steps.append(
            {
                "step": "github",
                "status": "dry_run" if dry_run else "ok",
                "detail": f"{gh_res['repo']} · {gh_res['tagName']}",
            }
        )
        return gh_res

    def publish_android_release(self, payload: dict[str, Any]) -> dict[str, Any]:
        cfg = self.config_store.effective()
        source_mode = str(payload.get("sourceMode", "upload")).strip()
        channel = str(payload.get("channel", "prod")).strip()
        if not channel:
            raise ops.OpsError("渠道不能为空")
        version_name = ops.validate_semver(str(payload.get("versionName", "")), "versionName")
        version_code = int(payload.get("versionCode", 0))
        if version_code <= 0:
            raise ops.OpsError("版本码必须大于 0")
        min_supported_code = int(payload.get("minSupportedCode", 0) or 0)
        mandatory = bool(payload.get("mandatory", False))
        changelog = str(payload.get("changelog", "") or "")
        overwrite = bool(payload.get("overwrite", False))
        skip_upload = bool(payload.get("skipUpload", False))
        skip_verify = bool(payload.get("skipVerify", False))
        dry_run = bool(payload.get("dryRun", False))
        sync_gh = bool(payload["syncGithubRelease"]) if "syncGithubRelease" in payload else True
        gh_repo = str(payload.get("githubRepo") or cfg.get("DOSO_ANDROID_GITHUB_REPO") or "").strip()

        if source_mode == "upload":
            apk_path = self.uploads.resolve(str(payload.get("uploadId", "")).strip())
        elif source_mode == "local_file":
            apk_path = Path(str(payload.get("localPath", "")).strip().strip('"').strip("'"))
            if not apk_path.is_file():
                raise ops.OpsError(f"APK 文件不存在: {apk_path}")
        else:
            raise ops.OpsError(f"不支持的文件来源: {source_mode}")

        apk_sha, apk_size = ops.sha256_file(apk_path)
        object_key = str(payload.get("objectKey", "") or "").strip().lstrip("/")
        if not object_key:
            object_key = ops.default_android_object_key(channel, version_name, version_code)

        gh_spec = (
            ops.build_android_github_release_spec(
                channel=channel,
                version_name=version_name,
                version_code=version_code,
                apk_sha256=apk_sha,
                apk_size_bytes=apk_size,
                object_key=object_key,
                changelog=changelog,
                mandatory=mandatory,
                min_supported_code=min_supported_code,
                repo=gh_repo,
            )
            if sync_gh
            else None
        )

        steps: list[dict[str, Any]] = []
        upload_result: dict[str, Any] | None = None
        if not skip_upload:
            upload_result = ops.upload_to_oss(
                file_path=apk_path,
                object_key=object_key,
                bucket=cfg["DOSO_OSS_BUCKET"],
                endpoint=cfg["DOSO_OSS_ENDPOINT"],
                content_type="application/vnd.android.package-archive",
                overwrite=overwrite,
                dry_run=dry_run,
                ak_id=cfg["DOSO_OSS_ACCESS_KEY_ID"],
                ak_secret=cfg["DOSO_OSS_ACCESS_KEY_SECRET"],
            )
            steps.append(
                {
                    "step": "upload",
                    "status": "dry_run" if dry_run else "ok",
                    "detail": f"{object_key} ({apk_size} B)",
                }
            )
        else:
            steps.append({"step": "upload", "status": "skipped", "detail": "跳过对象上传"})

        publish_payload = {
            "channel": channel,
            "versionName": version_name,
            "versionCode": version_code,
            "minSupportedCode": min_supported_code,
            "mandatory": mandatory,
            "changelog": changelog,
            "apkSha256": apk_sha,
            "apkSizeBytes": apk_size,
            "objectKey": object_key,
        }

        if dry_run:
            gh_preview = self._sync_github_release_step(
                cfg,
                gh_spec,
                asset_path=apk_path,
                overwrite=overwrite,
                dry_run=True,
                steps=steps,
            )
            return {
                "dryRun": True,
                "steps": steps,
                "upload": upload_result,
                "publishPayload": publish_payload,
                "githubRelease": gh_preview,
            }

        token = self._require_token(cfg)
        base_url = cfg["DOSO_OTA_CLOUD_URL"]
        _, published = ops.api_call(base_url, "POST", "/v1/apps/android/releases", token, body=publish_payload)
        steps.append({"step": "publish", "status": "ok", "detail": f"已发布 {version_name} ({version_code})"})

        verified: dict[str, Any] | None = None
        if not skip_verify:
            probe_code = max(0, version_code - 1)
            _, latest = ops.api_call(
                base_url,
                "GET",
                f"/v1/apps/android/latest?channel={urllib.parse.quote(channel)}&version_code={probe_code}",
                token=None,
            )
            if (
                not isinstance(latest, dict)
                or latest.get("versionCode") != version_code
                or str(latest.get("apkSha256", "")).lower() != apk_sha.lower()
                or not latest.get("updateAvailable")
            ):
                raise ops.OpsError("云端公开更新接口校验不一致")
            verified = {
                "updateAvailable": latest.get("updateAvailable"),
                "versionCode": latest.get("versionCode"),
                "apkSha256": latest.get("apkSha256"),
            }
            steps.append({"step": "verify", "status": "ok", "detail": "更新检测接口校验通过"})

        gh_result = self._sync_github_release_step(
            cfg,
            gh_spec,
            asset_path=apk_path,
            overwrite=overwrite,
            dry_run=False,
            steps=steps,
        )

        return {
            "dryRun": False,
            "steps": steps,
            "upload": upload_result,
            "release": published,
            "verifiedLatest": verified,
            "githubRelease": gh_result,
        }

    @staticmethod
    def _extract_oss_key_from_url(raw_url: Any) -> str:
        url_str = str(raw_url or "").strip()
        if not url_str:
            return ""
        parsed = urllib.parse.urlparse(url_str)
        host = (parsed.hostname or "").lower()
        if not host or host == "placeholder.invalid":
            return ""
        return urllib.parse.unquote(parsed.path or "").lstrip("/")

    def _collect_oss_key_guards(
        self, cfg: dict[str, str], *, require_releases: bool = False
    ) -> tuple[dict[str, str], dict[str, str]]:
        """Collect OSS object keys referenced by live releases so prod/stable/registered artifacts stay protected."""
        protected: dict[str, str] = {"prefix:apps/android/prod/": "正式版 App"}
        referenced: dict[str, str] = {}
        base_url = cfg.get("DOSO_OTA_CLOUD_URL", "").strip()
        token = cfg.get("DOSO_RELEASE_API_TOKEN", "").strip()
        if require_releases and (not base_url or not token):
            raise ops.OpsError("请先配置云端地址与发布令牌后再清理闲置包")
        if not base_url:
            protected["prefix:apps/android/"] = "App 存储保护"
            return protected, referenced

        def _fetch(path: str, use_token: bool) -> tuple[int | None, Any]:
            try:
                st, body = raw_http_json(base_url, "GET", path, token=token if use_token else None, timeout_s=6)
                return st, body
            except Exception:
                return None, None

        with ThreadPoolExecutor(max_workers=6) as pool:
            f_rel = pool.submit(_fetch, "/v1/releases", True) if token else None
            f_app_all = pool.submit(_fetch, "/v1/apps/android/releases", True) if token else None
            f_app = {
                ch: pool.submit(
                    _fetch,
                    f"/v1/apps/android/latest?channel={urllib.parse.quote(ch)}&version_code=0",
                    False,
                )
                for ch in ANDROID_CHANNELS
            }
            st_rel, rels = f_rel.result() if f_rel else (None, None)
            if require_releases and (st_rel != 200 or not isinstance(rels, list)):
                raise ops.OpsError("无法读取云端版本列表，已取消清理以保护线上资源")
            if st_rel == 200 and isinstance(rels, list):
                for r in rels:
                    if not isinstance(r, dict):
                        continue
                    rid = str(r.get("releaseId") or "").strip()
                    ch = str(r.get("channel") or "").strip()
                    ver = str(r.get("version") or "").strip()
                    ref_tag = f"固件 {ch} v{ver}" if (ch and ver) else (f"固件 {ch}" if ch else (f"固件 {rid}" if rid else "已登记固件"))
                    prot_reason = "线上稳定版" if ch == "stable" else (f"已登记固件 ({ch})" if ch else "已登记固件")

                    candidate_keys: list[str] = []
                    direct_key = str(r.get("objectKey") or "").strip().lstrip("/")
                    if direct_key:
                        candidate_keys.append(direct_key)
                    bundle_keys = r.get("bundleObjectKeys")
                    if isinstance(bundle_keys, list):
                        for bk in bundle_keys:
                            clean_bk = str(bk or "").strip().lstrip("/")
                            if clean_bk:
                                candidate_keys.append(clean_bk)
                    for url_field in ("artifactUrl", "downloadUrl"):
                        fallback_key = self._extract_oss_key_from_url(r.get(url_field))
                        if fallback_key:
                            candidate_keys.append(fallback_key)
                    bundle_items = r.get("bundleItems")
                    if isinstance(bundle_items, list):
                        for item in bundle_items:
                            if not isinstance(item, dict):
                                continue
                            ik = str(item.get("objectKey") or "").strip().lstrip("/")
                            if ik:
                                candidate_keys.append(ik)
                            for url_field in ("artifactUrl", "downloadUrl"):
                                ifk = self._extract_oss_key_from_url(item.get(url_field))
                                if ifk:
                                    candidate_keys.append(ifk)
                            item_rid = str(item.get("releaseId") or "").strip()
                            if item_rid:
                                candidate_keys.append(f"rid:{item_rid}")
                    if rid and ch:
                        candidate_keys.append(f"firmware/{ch}/{rid}.tar.gz")
                    if rid:
                        candidate_keys.append(f"rid:{rid}")

                    for key in candidate_keys:
                        if not key:
                            continue
                        if ch == "stable" or key not in referenced:
                            referenced[key] = ref_tag
                        if ch == "stable" or key not in protected:
                            protected[key] = prot_reason

            st_app_all, body_app_all = f_app_all.result() if f_app_all else (None, None)
            android_releases: list[Any] | None = None
            if st_app_all == 200:
                if isinstance(body_app_all, dict) and isinstance(body_app_all.get("releases"), list):
                    android_releases = body_app_all["releases"]
                elif isinstance(body_app_all, list):
                    android_releases = body_app_all

            if android_releases is None:
                # Fail safe when /v1/apps/android/releases is unavailable (e.g., older SWAS or network error).
                protected["prefix:apps/android/"] = "App 存储保护"
            else:
                for item in android_releases:
                    if not isinstance(item, dict):
                        continue
                    ch = str(item.get("channel") or "").strip()
                    ver_name = str(item.get("versionName") or "").strip()
                    ver_code = item.get("versionCode")
                    obj_key = str(item.get("objectKey") or "").strip().lstrip("/")
                    if not obj_key:
                        obj_key = self._extract_oss_key_from_url(item.get("downloadUrl"))
                    if not obj_key:
                        continue
                    if ver_name and ver_code is not None:
                        tag = f"App {ch} v{ver_name} ({ver_code})" if ch else f"App v{ver_name} ({ver_code})"
                    elif ver_name:
                        tag = f"App {ch} v{ver_name}" if ch else f"App v{ver_name}"
                    else:
                        tag = f"App {ch}" if ch else "已登记 App"
                    referenced[obj_key] = tag
                    protected[obj_key] = "线上正式版" if ch == "prod" else (f"已登记 App ({ch})" if ch else "已登记 App")

            for ch, fut in f_app.items():
                st_a, app_rel = fut.result()
                if st_a != 200 or not isinstance(app_rel, dict):
                    continue
                obj_key = str(app_rel.get("objectKey") or "").strip().lstrip("/")
                if not obj_key:
                    obj_key = self._extract_oss_key_from_url(app_rel.get("downloadUrl"))
                ver_name = str(app_rel.get("versionName") or "").strip()
                ver_code = app_rel.get("versionCode")
                if not obj_key:
                    continue
                referenced[obj_key] = f"App {ch} v{ver_name} ({ver_code})" if ver_name else f"App {ch}"
                if ch == "prod":
                    protected[obj_key] = "线上正式版"
                elif obj_key not in protected:
                    protected[obj_key] = f"已登记 App ({ch})"

        return protected, referenced

    def list_oss_objects(self, prefix: str = "") -> dict[str, Any]:
        cfg = self.config_store.effective()
        protected, referenced = self._collect_oss_key_guards(cfg)
        return cloud_ops.oss_list_objects(
            cfg,
            prefix=prefix,
            protected_keys=protected,
            referenced_keys=referenced,
        )

    def upload_oss_object(self, payload: dict[str, Any]) -> dict[str, Any]:
        cfg = self.config_store.effective()
        source_mode = str(payload.get("sourceMode") or "upload").strip()
        overwrite = bool(payload.get("overwrite", False))
        content_type = str(payload.get("contentType") or "").strip()

        if source_mode == "upload":
            upload_id = str(payload.get("uploadId") or "").strip()
            local_path, orig_name = self.uploads.resolve_record(upload_id)
        elif source_mode == "local_file":
            local_path = Path(str(payload.get("localPath") or "").strip().strip('"').strip("'"))
            if not local_path.is_file():
                raise cloud_ops.CloudOpsError(f"本地文件不存在: {local_path}")
            orig_name = local_path.name
        else:
            raise cloud_ops.CloudOpsError(f"不支持的文件来源: {source_mode}")

        raw_key = str(payload.get("objectKey") or "").strip().lstrip("/")
        if not raw_key:
            prefix_dir = str(payload.get("prefixDir") or "files/").strip().lstrip("/")
            if prefix_dir and not prefix_dir.endswith("/"):
                prefix_dir += "/"
            raw_key = f"{prefix_dir}{orig_name}"

        return cloud_ops.oss_upload_file(
            cfg,
            ops,
            local_path,
            raw_key,
            overwrite=overwrite,
            content_type=content_type,
        )

    def delete_oss_object(self, payload: dict[str, Any]) -> dict[str, Any]:
        cfg = self.config_store.effective()
        object_key = str(payload.get("objectKey") or "").strip()
        protected, _ = self._collect_oss_key_guards(cfg)
        return cloud_ops.oss_delete_object(cfg, ops, object_key, protected_keys=protected)

    def cleanup_unused_oss_objects(self, payload: dict[str, Any]) -> dict[str, Any]:
        cfg = self.config_store.effective()
        prefix = str(payload.get("prefix") or "").strip()
        dry_run = bool(payload.get("dryRun", False))
        protected, referenced = self._collect_oss_key_guards(cfg, require_releases=True)
        listed = cloud_ops.oss_list_objects(
            cfg,
            prefix=prefix,
            protected_keys=protected,
            referenced_keys=referenced,
        )
        all_objects = listed.get("objects") or []
        candidates = [
            obj for obj in all_objects
            if not obj.get("protected") and not obj.get("releaseTag")
        ]
        skipped_count = len(all_objects) - len(candidates)
        if dry_run:
            return {
                "dryRun": True,
                "candidateCount": len(candidates),
                "candidateBytes": sum(int(o.get("sizeBytes") or 0) for o in candidates),
                "skippedCount": skipped_count,
                "candidates": [
                    {
                        "key": o["key"],
                        "sizeBytes": int(o.get("sizeBytes") or 0),
                        "category": o.get("category") or "files",
                    }
                    for o in candidates
                ],
            }

        deleted_keys: list[str] = []
        deleted_bytes = 0
        failed: list[dict[str, str]] = []
        for obj in candidates:
            key = str(obj["key"])
            try:
                cloud_ops.oss_delete_object(cfg, ops, key, protected_keys=protected)
                deleted_keys.append(key)
                deleted_bytes += int(obj.get("sizeBytes") or 0)
            except Exception as exc:
                failed.append({"key": key, "error": str(exc)})
        return {
            "dryRun": False,
            "deletedCount": len(deleted_keys),
            "deletedBytes": deleted_bytes,
            "deletedKeys": deleted_keys,
            "skippedCount": skipped_count,
            "failed": failed,
        }


def make_handler(ctx: ConsoleContext) -> type[BaseHTTPRequestHandler]:
    class OtaConsoleHandler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format: str, *args: Any) -> None:
            if os.environ.get("DOSO_OTA_CONSOLE_QUIET") == "1":
                return
            sys.stderr.write(f"[ota-console] {self.address_string()} - {format % args}\n")

        def _send_security_headers(self) -> None:
            self.send_header("Cache-Control", "no-store")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("X-Frame-Options", "DENY")
            self.send_header("Referrer-Policy", "no-referrer")

        def _send_json(self, status: int, data: Any) -> None:
            raw = json.dumps(data, ensure_ascii=False).encode("utf-8")
            try:
                self.send_response(status)
                self._send_security_headers()
                self.send_header("Content-Type", "application/json; charset=utf-8")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)
            except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
                pass

        def _send_bytes(self, status: int, content_type: str, data: bytes) -> None:
            try:
                self.send_response(status)
                self._send_security_headers()
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
            except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
                pass

        def _check_local_guard(self, is_mutation: bool) -> bool:
            if ctx.allow_remote:
                return True
            host_hdr = (self.headers.get("Host") or "").strip().lower()
            host_only = host_hdr.split(":")[0] if not host_hdr.startswith("[") else host_hdr.split("]")[0] + "]"
            if host_only not in ("127.0.0.1", "localhost", "[::1]"):
                self._send_json(HTTPStatus.FORBIDDEN, {"error": "forbidden_host"})
                return False
            if is_mutation:
                origin = (self.headers.get("Origin") or "").strip()
                if origin:
                    parsed = urllib.parse.urlparse(origin)
                    if parsed.hostname not in ("127.0.0.1", "localhost", "::1"):
                        self._send_json(HTTPStatus.FORBIDDEN, {"error": "forbidden_origin"})
                        return False
                if self.headers.get("X-DOSO-Console") != "1":
                    self._send_json(HTTPStatus.FORBIDDEN, {"error": "missing_console_header"})
                    return False
            return True

        def _read_json_body(self) -> dict[str, Any]:
            length_raw = self.headers.get("Content-Length", "0").strip()
            try:
                length = int(length_raw)
            except ValueError as exc:
                raise ops.OpsError("无效的请求长度") from exc
            if length < 0 or length > MAX_JSON_BODY_BYTES:
                raise ops.OpsError("请求体超出限制")
            if length == 0:
                return {}
            raw = self.rfile.read(length)
            try:
                parsed = json.loads(raw.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                raise ops.OpsError("请求体不是合法 JSON") from exc
            if not isinstance(parsed, dict):
                raise ops.OpsError("请求体必须是 JSON 对象")
            return parsed

        def _serve_static(self, req_path: str) -> None:
            rel = "index.html" if req_path in ("", "/") else req_path.lstrip("/")
            if ".." in rel.split("/") or "\\" in rel:
                self._send_json(HTTPStatus.FORBIDDEN, {"error": "invalid_path"})
                return
            target = (WEB_DIR / rel).resolve()
            if WEB_DIR.resolve() not in target.parents and target != WEB_DIR.resolve():
                self._send_json(HTTPStatus.FORBIDDEN, {"error": "invalid_path"})
                return
            if not target.is_file():
                self._send_json(HTTPStatus.NOT_FOUND, {"error": "not_found"})
                return
            mime, _ = mimetypes.guess_type(str(target))
            content_type = mime or "application/octet-stream"
            if content_type.startswith(("text/", "application/javascript", "application/json")):
                content_type += "; charset=utf-8"
            self._send_bytes(HTTPStatus.OK, content_type, target.read_bytes())

        def do_GET(self) -> None:
            if not self._check_local_guard(is_mutation=False):
                return
            parsed = urllib.parse.urlparse(self.path)
            path = parsed.path
            try:
                if path == "/api/config":
                    self._send_json(HTTPStatus.OK, ctx.config_store.public_view())
                    return
                if path == "/api/config/export":
                    if not self._check_local_guard(is_mutation=True):
                        return
                    self._send_json(HTTPStatus.OK, ctx.config_store.export_bundle())
                    return
                if path == "/api/health":
                    self._send_json(HTTPStatus.OK, ctx.check_health())
                    return
                if path == "/api/overview":
                    qs = urllib.parse.parse_qs(parsed.query)
                    force = qs.get("force", ["0"])[0] == "1"
                    light = qs.get("light", ["0"])[0] == "1"
                    fast = qs.get("fast", ["0"])[0] == "1"
                    self._send_json(HTTPStatus.OK, ctx.get_overview(force=force, light=light, fast=fast))
                    return
                if path == "/api/local-artifacts":
                    self._send_json(HTTPStatus.OK, detect_local_artifacts())
                    return
                if path == "/api/ops/tunnels":
                    cfg = ctx.config_store.effective()
                    self._send_json(HTTPStatus.OK, robot_ops.discover_tunnels(cfg))
                    return
                if path == "/api/accounts":
                    cfg = ctx.config_store.effective()
                    self._send_json(HTTPStatus.OK, fleet_ops.list_accounts(cfg))
                    return
                if path == "/api/cloud/status":
                    cfg = ctx.config_store.effective()
                    self._send_json(HTTPStatus.OK, cloud_ops.get_cloud_server_status(cfg))
                    return
                if path == "/api/cloud/oss/list":
                    qs = urllib.parse.parse_qs(parsed.query)
                    prefix = qs.get("prefix", [""])[0]
                    self._send_json(HTTPStatus.OK, ctx.list_oss_objects(prefix))
                    return
                if path == "/api/github/releases":
                    cfg = ctx.config_store.effective()
                    qs = urllib.parse.parse_qs(parsed.query)
                    repo = qs.get("repo", [""])[0]
                    self._send_json(HTTPStatus.OK, cloud_ops.list_github_releases(cfg, repo=repo))
                    return

                m_dev_cmds = re.fullmatch(r"/api/devices/([^/]+)/commands", path)
                if m_dev_cmds:
                    cfg = ctx.config_store.effective()
                    token = ctx._require_token(cfg)
                    dev_id = ops.validate_device_id(urllib.parse.unquote(m_dev_cmds.group(1)))
                    _, data = ops.api_call(
                        cfg["DOSO_OTA_CLOUD_URL"],
                        "GET",
                        f"/v1/devices/{urllib.parse.quote(dev_id)}/commands",
                        token,
                    )
                    self._send_json(HTTPStatus.OK, data)
                    return

                m_dev_rel = re.fullmatch(r"/api/devices/([^/]+)/releases", path)
                if m_dev_rel:
                    cfg = ctx.config_store.effective()
                    token = ctx._require_token(cfg)
                    dev_id = ops.validate_device_id(urllib.parse.unquote(m_dev_rel.group(1)))
                    _, data = ops.api_call(
                        cfg["DOSO_OTA_CLOUD_URL"],
                        "GET",
                        f"/v1/devices/{urllib.parse.quote(dev_id)}/firmware/releases",
                        token,
                    )
                    self._send_json(HTTPStatus.OK, data)
                    return

                m_job = re.fullmatch(r"/api/jobs/([^/]+)/([^/]+)", path)
                if m_job:
                    cfg = ctx.config_store.effective()
                    token = ctx._require_token(cfg)
                    dev_id = ops.validate_device_id(urllib.parse.unquote(m_job.group(1)))
                    job_id = urllib.parse.unquote(m_job.group(2))
                    _, data = ops.api_call(
                        cfg["DOSO_OTA_CLOUD_URL"],
                        "GET",
                        f"/v1/devices/{urllib.parse.quote(dev_id)}/firmware/jobs/{urllib.parse.quote(job_id)}",
                        token,
                    )
                    if isinstance(data, dict):
                        ctx.jobs.record(data)
                    self._send_json(HTTPStatus.OK, data)
                    return

                if path.startswith("/api/"):
                    self._send_json(HTTPStatus.NOT_FOUND, {"error": "unknown_api"})
                    return

                self._serve_static(path)
            except (
                ops.OpsError,
                robot_ops.RobotOpsError,
                provision_ops.ProvisionError,
                fleet_ops.FleetOpsError,
                cloud_ops.CloudOpsError,
            ) as exc:
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": str(exc)})
            except Exception as exc:
                self._send_json(HTTPStatus.INTERNAL_SERVER_ERROR, {"error": str(exc)})

        def do_POST(self) -> None:
            if not self._check_local_guard(is_mutation=True):
                return
            parsed = urllib.parse.urlparse(self.path)
            path = parsed.path
            try:
                if path == "/api/uploads":
                    raw_len = self.headers.get("Content-Length", "0").strip()
                    length = int(raw_len)
                    raw_name = urllib.parse.unquote(self.headers.get("X-Upload-Filename", "artifact.bin"))
                    rec = ctx.uploads.save_stream(self.rfile, length, raw_name)
                    self._send_json(HTTPStatus.CREATED, rec)
                    return

                body = self._read_json_body()

                if path == "/api/config":
                    updated = ctx.config_store.update(body)
                    ctx.invalidate_caches()
                    self._send_json(HTTPStatus.OK, updated)
                    return

                if path == "/api/config/import":
                    imported = ctx.config_store.import_bundle(body)
                    ctx.invalidate_caches()
                    self._send_json(HTTPStatus.OK, imported)
                    return

                if path == "/api/inspect-path":
                    info = inspect_local_path(str(body.get("path", "")))
                    self._send_json(HTTPStatus.OK, info)
                    return

                if path == "/api/pick-path":
                    picked = open_native_picker(str(body.get("kind", "file")))
                    self._send_json(HTTPStatus.OK, picked)
                    return

                if path == "/api/releases/publish":
                    res = ctx.publish_robot_release(body)
                    ctx.invalidate_overview_cache()
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/releases/bundle":
                    cfg = ctx.config_store.effective()
                    token = ctx._require_token(cfg)
                    release_id = ops.validate_release_id(str(body.get("releaseId", "")))
                    version = ops.validate_semver(str(body.get("version", "")))
                    sequence = int(body.get("sequence", 0))
                    if sequence <= 0:
                        raise ops.OpsError("版本序号必须大于 0")
                    channel = str(body.get("channel", "stable")).strip()
                    src_ids = [str(s).strip() for s in (body.get("sourceReleaseIds") or []) if str(s).strip()]
                    if not src_ids:
                        raise ops.OpsError("请至少勾选 1 个组件版本")
                    bundle_payload: dict[str, Any] = {
                        "releaseId": release_id,
                        "version": version,
                        "sequence": sequence,
                        "channel": channel,
                        "sourceReleaseIds": src_ids,
                        "minimumBootloaderVersion": str(body.get("minBootloader") or "1.0.0").strip(),
                        "minimumBrainstemVersion": str(body.get("minBrainstem") or "0.0.1").strip(),
                        "minimumBatteryPercent": int(body.get("minBattery", 20)),
                        "healthTimeoutMs": int(body.get("healthTimeoutMs", 30000)),
                    }
                    raw_min_app = str(body.get("minAppVersion", "") or "").strip()
                    if raw_min_app:
                        bundle_payload["minAppVersion"] = ops.validate_semver(
                            raw_min_app.lstrip("vV"), "minAppVersion"
                        )
                    parsed_requires = ops.parse_requires_spec(body.get("requires"))
                    if parsed_requires:
                        bundle_payload["requires"] = parsed_requires
                    raw_changelog = str(body.get("changelog", "") or "").strip()
                    if raw_changelog:
                        bundle_payload["changelog"] = raw_changelog
                    st_b, rel = ops.api_call(
                        cfg["DOSO_OTA_CLOUD_URL"],
                        "POST",
                        "/v1/releases/bundle",
                        token,
                        body=bundle_payload,
                    )
                    ctx.invalidate_overview_cache()
                    self._send_json(HTTPStatus.CREATED if st_b == 201 else HTTPStatus.OK, rel)
                    return

                if path == "/api/devices/upsert":
                    cfg = ctx.config_store.effective()
                    token = ctx._require_token(cfg)
                    raw_id = str(body.get("deviceId") or "").strip()
                    dev_id = ops.validate_device_id(raw_id) if raw_id else str(uuid.uuid4())
                    tags_raw = body.get("tags", [])
                    if isinstance(tags_raw, str):
                        tags = [t.strip() for t in re.split(r"[,，\s]+", tags_raw) if t.strip()]
                    elif isinstance(tags_raw, list):
                        tags = [str(t).strip() for t in tags_raw if str(t).strip()]
                    else:
                        tags = []
                    dev_payload = {
                        "model": str(body.get("model") or cfg["DOSO_DEFAULT_MODEL"]).strip(),
                        "hardwareRevision": str(body.get("hardwareRevision") or cfg["DOSO_DEFAULT_HW_REV"]).strip(),
                        "enabled": bool(body.get("enabled", True)),
                        "ring": str(body.get("ring") or "prod").strip(),
                        "tags": tags,
                    }
                    _, saved = ops.api_call(
                        cfg["DOSO_OTA_CLOUD_URL"],
                        "PUT",
                        f"/v1/devices/{urllib.parse.quote(dev_id)}",
                        token,
                        body=dev_payload,
                    )
                    self._send_json(HTTPStatus.OK, saved)
                    return

                m_dev_cmd_cancel = re.fullmatch(r"/api/devices/([^/]+)/commands/([^/]+)/cancel", path)
                if m_dev_cmd_cancel:
                    cfg = ctx.config_store.effective()
                    token = ctx._require_token(cfg)
                    dev_id = ops.validate_device_id(urllib.parse.unquote(m_dev_cmd_cancel.group(1)))
                    cmd_id = urllib.parse.unquote(m_dev_cmd_cancel.group(2)).strip()
                    _, cancelled = ops.api_call(
                        cfg["DOSO_OTA_CLOUD_URL"],
                        "POST",
                        f"/v1/devices/{urllib.parse.quote(dev_id)}/commands/{urllib.parse.quote(cmd_id)}/cancel",
                        token,
                        body={},
                    )
                    self._send_json(HTTPStatus.OK, cancelled)
                    return

                m_dev_cmd = re.fullmatch(r"/api/devices/([^/]+)/commands", path)
                if m_dev_cmd:
                    cfg = ctx.config_store.effective()
                    token = ctx._require_token(cfg)
                    dev_id = ops.validate_device_id(urllib.parse.unquote(m_dev_cmd.group(1)))
                    cmd_kind = str(body.get("kind") or "").strip()
                    if not cmd_kind or cmd_kind not in ALLOWED_REMOTE_COMMAND_KINDS:
                        raise ops.OpsError(f"不支持的远控指令: {cmd_kind or 'empty'}")
                    cmd_payload: dict[str, Any] = {"kind": cmd_kind}
                    if body.get("unit"):
                        cmd_payload["unit"] = str(body["unit"]).strip()
                    if body.get("lines") is not None:
                        cmd_payload["lines"] = int(body["lines"])
                    if body.get("component"):
                        cmd_payload["component"] = str(body["component"]).strip()
                    if body.get("ttlSeconds") is not None:
                        cmd_payload["ttlSeconds"] = int(body["ttlSeconds"])
                    st_c, created = ops.api_call(
                        cfg["DOSO_OTA_CLOUD_URL"],
                        "POST",
                        f"/v1/devices/{urllib.parse.quote(dev_id)}/commands",
                        token,
                        body=cmd_payload,
                    )
                    ctx.invalidate_overview_cache()
                    self._send_json(HTTPStatus.ACCEPTED if st_c == 202 else HTTPStatus.OK, created)
                    return

                m_dev_del = re.fullmatch(r"/api/devices/([^/]+)/delete", path)
                if m_dev_del:
                    cfg = ctx.config_store.effective()
                    token = ctx._require_token(cfg)
                    dev_id = ops.validate_device_id(urllib.parse.unquote(m_dev_del.group(1)))
                    _, deleted = ops.api_call(
                        cfg["DOSO_OTA_CLOUD_URL"],
                        "DELETE",
                        f"/v1/devices/{urllib.parse.quote(dev_id)}",
                        token,
                    )
                    self._send_json(HTTPStatus.OK, deleted)
                    return

                if path == "/api/provision/probe":
                    cfg = ctx.config_store.effective()
                    res = provision_ops.probe_robot(cfg, body)
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/provision/run":
                    cfg = ctx.config_store.effective()
                    res = provision_ops.provision_robot(cfg, ops, body, repo_root=REPO_ROOT)
                    ctx.invalidate_caches()
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/provision/finish-mqtt":
                    cfg = ctx.config_store.effective()
                    res = provision_ops.finish_mqtt_on_robot(cfg, body)
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/fleet/patrol":
                    cfg = ctx.config_store.effective()
                    ov = ctx.get_overview()
                    res = fleet_ops.patrol_fleet(
                        cfg,
                        fleet_entries=ov.get("fleet") or [],
                        port_credentials=body.get("portCredentials") or {},
                    )
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/fleet/batch-ring":
                    cfg = ctx.config_store.effective()
                    token = ctx._require_token(cfg)
                    ring = str(body.get("ring") or "").strip()
                    if ring not in ("dev", "canary", "prod"):
                        raise fleet_ops.FleetOpsError("分环必须是 dev / canary / prod")
                    dev_ids = [str(d).strip() for d in (body.get("deviceIds") or []) if str(d).strip()]
                    if not dev_ids:
                        raise fleet_ops.FleetOpsError("请至少选择 1 台机器狗")
                    _, current_regs = ops.api_call(cfg["DOSO_OTA_CLOUD_URL"], "GET", "/v1/devices", token)
                    reg_map = {str(r["deviceId"]): r for r in (current_regs or []) if isinstance(r, dict) and r.get("deviceId")}
                    results = []
                    for raw_id in dev_ids:
                        did = ops.validate_device_id(raw_id)
                        existing = reg_map.get(did) or {}
                        payload_put = {
                            "model": str(existing.get("model") or cfg["DOSO_DEFAULT_MODEL"]),
                            "hardwareRevision": str(existing.get("hardwareRevision") or cfg["DOSO_DEFAULT_HW_REV"]),
                            "enabled": existing.get("enabled", True) is not False,
                            "ring": ring,
                            "tags": list(existing.get("tags") or []),
                        }
                        try:
                            _, saved = ops.api_call(
                                cfg["DOSO_OTA_CLOUD_URL"],
                                "PUT",
                                f"/v1/devices/{urllib.parse.quote(did)}",
                                token,
                                body=payload_put,
                            )
                            results.append({"deviceId": did, "ok": True, "ring": saved.get("ring", ring)})
                        except Exception as exc:
                            results.append({"deviceId": did, "ok": False, "error": str(exc)})
                    self._send_json(HTTPStatus.OK, {"ring": ring, "results": results})
                    return

                if path == "/api/fleet/preflight":
                    dev_ids = [str(d).strip() for d in (body.get("deviceIds") or []) if str(d).strip()]
                    res = ctx.get_preflight_summary(dev_ids)
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/fleet/batch-push":
                    cfg = ctx.config_store.effective()
                    token = ctx._require_token(cfg)
                    release_id = ops.validate_release_id(str(body.get("releaseId") or ""))
                    dev_ids = [str(d).strip() for d in (body.get("deviceIds") or []) if str(d).strip()]
                    if not dev_ids:
                        raise fleet_ops.FleetOpsError("请至少选择 1 台机器狗")
                    skip_unsafe = bool(body.get("skipUnsafe", False))
                    preflight_by_id: dict[str, dict[str, Any]] = {}
                    unsafe_count = 0
                    if skip_unsafe:
                        pf_res = ctx.get_preflight_summary(dev_ids)
                        unsafe_count = int(pf_res.get("unsafeCount") or 0)
                        for item in pf_res.get("devices") or []:
                            preflight_by_id[str(item["deviceId"])] = item["preflight"]
                    else:
                        try:
                            pf_res = ctx.get_preflight_summary(dev_ids)
                            unsafe_count = int(pf_res.get("unsafeCount") or 0)
                            for item in pf_res.get("devices") or []:
                                preflight_by_id[str(item["deviceId"])] = item["preflight"]
                        except Exception:
                            pass
                    ts_key = int(time.time())
                    results = []
                    for raw_id in dev_ids:
                        did = ops.validate_device_id(raw_id)
                        pf = preflight_by_id.get(did)
                        if skip_unsafe and pf and pf.get("status") == "blocked":
                            reasons = "、".join(b["label"] for b in (pf.get("blockers") or []))
                            results.append(
                                {
                                    "deviceId": did,
                                    "ok": False,
                                    "skipped": True,
                                    "error": reasons or "预检未通过",
                                    "preflight": pf,
                                }
                            )
                            continue
                        idem = f"batch-{release_id}-{did[:8]}-{ts_key}"
                        try:
                            _, job = ops.api_call(
                                cfg["DOSO_OTA_CLOUD_URL"],
                                "POST",
                                f"/v1/devices/{urllib.parse.quote(did)}/firmware/jobs",
                                token,
                                body={"releaseId": release_id, "idempotencyKey": idem},
                            )
                            if isinstance(job, dict):
                                ctx.jobs.record(job)
                            results.append(
                                {
                                    "deviceId": did,
                                    "ok": True,
                                    "jobId": (job or {}).get("jobId"),
                                    **({"preflight": pf} if pf is not None else {}),
                                }
                            )
                        except Exception as exc:
                            results.append(
                                {
                                    "deviceId": did,
                                    "ok": False,
                                    "error": str(exc),
                                    **({"preflight": pf} if pf is not None else {}),
                                }
                            )
                    ctx.invalidate_overview_cache()
                    self._send_json(
                        HTTPStatus.OK,
                        {"releaseId": release_id, "unsafeCount": unsafe_count, "results": results},
                    )
                    return

                if path == "/api/ops/error-logs":
                    cfg = ctx.config_store.effective()
                    res = fleet_ops.fetch_robot_error_logs(
                        cfg,
                        body.get("target") or {},
                        int(body.get("hours") or 2),
                        int(body.get("lines") or 80),
                    )
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/accounts/role":
                    cfg = ctx.config_store.effective()
                    res = fleet_ops.update_account_role(
                        cfg, str(body.get("userId") or ""), str(body.get("appRole") or "")
                    )
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/cloud/service":
                    cfg = ctx.config_store.effective()
                    res = cloud_ops.control_cloud_service(
                        cfg,
                        str(body.get("kind") or ""),
                        str(body.get("name") or ""),
                        str(body.get("action") or ""),
                    )
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/cloud/logs":
                    cfg = ctx.config_store.effective()
                    res = cloud_ops.get_cloud_service_logs(
                        cfg,
                        str(body.get("kind") or ""),
                        str(body.get("name") or ""),
                        int(body.get("lines") or 120),
                        str(body.get("keyword") or ""),
                    )
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/cloud/exec":
                    cfg = ctx.config_store.effective()
                    res = cloud_ops.cloud_exec_command(
                        cfg,
                        str(body.get("command") or ""),
                        cwd=str(body.get("cwd") or "/home/admin"),
                        timeout_s=int(body.get("timeoutSeconds") or 30),
                    )
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/cloud/files/list":
                    cfg = ctx.config_store.effective()
                    res = cloud_ops.cloud_list_dir(cfg, str(body.get("path") or "/opt/doso"))
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/cloud/files/read":
                    cfg = ctx.config_store.effective()
                    res = cloud_ops.cloud_read_text_file(cfg, str(body.get("path") or ""))
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/cloud/files/write":
                    cfg = ctx.config_store.effective()
                    res = cloud_ops.cloud_write_text_file(
                        cfg,
                        str(body.get("path") or ""),
                        str(body.get("content") or ""),
                    )
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/cloud/files/upload":
                    cfg = ctx.config_store.effective()
                    local_path, orig_name = ctx.uploads.resolve_record(str(body.get("uploadId") or "").strip())
                    res = cloud_ops.cloud_upload_file(
                        cfg,
                        str(body.get("remoteDir") or "/tmp"),
                        local_path,
                        str(body.get("filename") or orig_name),
                    )
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/cloud/files/download":
                    cfg = ctx.config_store.effective()
                    fname, data = cloud_ops.cloud_download_file_bytes(cfg, str(body.get("path") or ""))
                    try:
                        self.send_response(HTTPStatus.OK)
                        self._send_security_headers()
                        self.send_header("Content-Type", "application/octet-stream")
                        self.send_header(
                            "Content-Disposition",
                            f"attachment; filename*=UTF-8''{urllib.parse.quote(fname)}",
                        )
                        self.send_header("Content-Length", str(len(data)))
                        self.end_headers()
                        self.wfile.write(data)
                    except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
                        pass
                    return

                if path == "/api/cloud/files/mkdir":
                    cfg = ctx.config_store.effective()
                    res = cloud_ops.cloud_make_dir(cfg, str(body.get("path") or ""))
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/cloud/files/delete":
                    cfg = ctx.config_store.effective()
                    res = cloud_ops.cloud_delete_path(cfg, str(body.get("path") or ""))
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/cloud/oss/upload":
                    res = ctx.upload_oss_object(body)
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/cloud/oss/presign":
                    cfg = ctx.config_store.effective()
                    res = cloud_ops.oss_presign_get_url(
                        cfg,
                        str(body.get("objectKey") or ""),
                        int(body.get("ttlSeconds") or 1800),
                    )
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/cloud/oss/delete":
                    res = ctx.delete_oss_object(body)
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/cloud/oss/cleanup-unused":
                    res = ctx.cleanup_unused_oss_objects(body)
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/devices/owner":
                    cfg = ctx.config_store.effective()
                    res = fleet_ops.update_device_owner(
                        cfg, str(body.get("deviceId") or ""), str(body.get("ownerEmail") or "")
                    )
                    ctx.invalidate_caches()
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/ops/status":
                    cfg = ctx.config_store.effective()
                    self._send_json(HTTPStatus.OK, robot_ops.get_robot_status(cfg, body.get("target") or {}))
                    return

                if path == "/api/ops/service":
                    cfg = ctx.config_store.effective()
                    res = robot_ops.control_service(
                        cfg,
                        body.get("target") or {},
                        str(body.get("unit") or ""),
                        str(body.get("action") or ""),
                    )
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/ops/can/get":
                    cfg = ctx.config_store.effective()
                    res = robot_ops.get_can_config(cfg, body.get("target") or {})
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/ops/can/set":
                    cfg = ctx.config_store.effective()
                    res = robot_ops.update_can_config(
                        cfg,
                        body.get("target") or {},
                        body.get("mapping") or {},
                        restart_brainstem=bool(body.get("restartBrainstem", True)),
                    )
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/ops/logs":
                    cfg = ctx.config_store.effective()
                    res = robot_ops.get_service_logs(
                        cfg,
                        body.get("target") or {},
                        str(body.get("unit") or ""),
                        int(body.get("lines") or 100),
                        str(body.get("keyword") or ""),
                    )
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/ops/files/list":
                    cfg = ctx.config_store.effective()
                    res = robot_ops.list_dir(cfg, body.get("target") or {}, str(body.get("path") or "/opt/doso"))
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/ops/files/read":
                    cfg = ctx.config_store.effective()
                    res = robot_ops.read_text_file(cfg, body.get("target") or {}, str(body.get("path") or ""))
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/ops/files/write":
                    cfg = ctx.config_store.effective()
                    res = robot_ops.write_text_file(
                        cfg,
                        body.get("target") or {},
                        str(body.get("path") or ""),
                        str(body.get("content") or ""),
                    )
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/ops/files/upload":
                    cfg = ctx.config_store.effective()
                    local_path, orig_name = ctx.uploads.resolve_record(str(body.get("uploadId") or "").strip())
                    res = robot_ops.upload_file(
                        cfg,
                        body.get("target") or {},
                        str(body.get("remoteDir") or "/tmp"),
                        local_path,
                        str(body.get("filename") or orig_name),
                    )
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/ops/files/download":
                    cfg = ctx.config_store.effective()
                    fname, data = robot_ops.download_file_bytes(
                        cfg, body.get("target") or {}, str(body.get("path") or "")
                    )
                    try:
                        self.send_response(HTTPStatus.OK)
                        self._send_security_headers()
                        self.send_header("Content-Type", "application/octet-stream")
                        self.send_header(
                            "Content-Disposition",
                            f"attachment; filename*=UTF-8''{urllib.parse.quote(fname)}",
                        )
                        self.send_header("Content-Length", str(len(data)))
                        self.end_headers()
                        self.wfile.write(data)
                    except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
                        pass
                    return

                if path == "/api/ops/files/mkdir":
                    cfg = ctx.config_store.effective()
                    res = robot_ops.make_dir(cfg, body.get("target") or {}, str(body.get("path") or ""))
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/ops/files/delete":
                    cfg = ctx.config_store.effective()
                    res = robot_ops.delete_path(cfg, body.get("target") or {}, str(body.get("path") or ""))
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/android/publish":
                    res = ctx.publish_android_release(body)
                    ctx.invalidate_caches()
                    self._send_json(HTTPStatus.OK, res)
                    return

                if path == "/api/jobs/start":
                    cfg = ctx.config_store.effective()
                    token = ctx._require_token(cfg)
                    dev_id = ops.validate_device_id(str(body.get("deviceId", "")))
                    rel_id = ops.validate_release_id(str(body.get("releaseId", "")))
                    idem = str(body.get("idempotencyKey", "") or "").strip() or f"console-{rel_id}-{dev_id}-{int(time.time())}"
                    _, job = ops.api_call(
                        cfg["DOSO_OTA_CLOUD_URL"],
                        "POST",
                        f"/v1/devices/{urllib.parse.quote(dev_id)}/firmware/jobs",
                        token,
                        body={"releaseId": rel_id, "idempotencyKey": idem},
                    )
                    if isinstance(job, dict):
                        ctx.jobs.record(job)
                    self._send_json(HTTPStatus.ACCEPTED, job)
                    return

                m_cancel = re.fullmatch(r"/api/jobs/([^/]+)/([^/]+)/cancel", path)
                if m_cancel:
                    cfg = ctx.config_store.effective()
                    token = ctx._require_token(cfg)
                    dev_id = ops.validate_device_id(urllib.parse.unquote(m_cancel.group(1)))
                    job_id = urllib.parse.unquote(m_cancel.group(2))
                    _, job = ops.api_call(
                        cfg["DOSO_OTA_CLOUD_URL"],
                        "POST",
                        f"/v1/devices/{urllib.parse.quote(dev_id)}/firmware/jobs/{urllib.parse.quote(job_id)}/cancel",
                        token,
                    )
                    if isinstance(job, dict):
                        ctx.jobs.record(job)
                    self._send_json(HTTPStatus.OK, job)
                    return

                if path == "/api/rollouts":
                    cfg = ctx.config_store.effective()
                    token = ctx._require_token(cfg)
                    release_id = ops.validate_release_id(str(body.get("releaseId", "")))
                    preset = str(body.get("preset", "standard"))
                    ro_payload: dict[str, Any] = {
                        "releaseId": release_id,
                        "stages": build_rollout_stages(preset, body),
                        "circuitBreaker": {
                            "maxFailureCount": int(body.get("maxFailureCount", 1)),
                            "maxFailureRate": float(body.get("maxFailureRate", 0.05)),
                        },
                    }
                    if body.get("rolloutId"):
                        ro_payload["rolloutId"] = str(body["rolloutId"]).strip()
                    if body.get("targetModel"):
                        ro_payload["targetModel"] = str(body["targetModel"]).strip()
                    if body.get("targetHardwareRevision"):
                        ro_payload["targetHardwareRevision"] = str(body["targetHardwareRevision"]).strip()
                    if isinstance(body.get("targetTags"), list) and body["targetTags"]:
                        ro_payload["targetTags"] = [str(t).strip() for t in body["targetTags"] if str(t).strip()]
                    _, rollout = ops.api_call(
                        cfg["DOSO_OTA_CLOUD_URL"],
                        "POST",
                        "/v1/rollouts",
                        token,
                        body=ro_payload,
                    )
                    self._send_json(HTTPStatus.CREATED, rollout)
                    return

                m_ro_act = re.fullmatch(r"/api/rollouts/([^/]+)/(promote|pause|resume|abort)", path)
                if m_ro_act:
                    cfg = ctx.config_store.effective()
                    token = ctx._require_token(cfg)
                    rid = urllib.parse.unquote(m_ro_act.group(1))
                    action = m_ro_act.group(2)
                    _, rollout = ops.api_call(
                        cfg["DOSO_OTA_CLOUD_URL"],
                        "POST",
                        f"/v1/rollouts/{urllib.parse.quote(rid)}/{action}",
                        token,
                    )
                    self._send_json(HTTPStatus.OK, rollout)
                    return

                self._send_json(HTTPStatus.NOT_FOUND, {"error": "unknown_api"})
            except (
                ops.OpsError,
                robot_ops.RobotOpsError,
                provision_ops.ProvisionError,
                fleet_ops.FleetOpsError,
                cloud_ops.CloudOpsError,
            ) as exc:
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": str(exc)})
            except ValueError as exc:
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": str(exc)})
            except Exception as exc:
                self._send_json(HTTPStatus.INTERNAL_SERVER_ERROR, {"error": str(exc)})

    return OtaConsoleHandler


def is_port_listening(host: str, port: int) -> bool:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.settimeout(0.4)
        return sock.connect_ex((host, port)) == 0


def create_server(
    host: str = "127.0.0.1",
    port: int = 8190,
    config_path: Path | None = None,
    allow_remote: bool = False,
) -> ThreadingHTTPServer:
    store = ConfigStore(config_path or default_config_path())
    ctx = ConsoleContext(store, allow_remote=allow_remote)
    handler_cls = make_handler(ctx)
    server = ThreadingHTTPServer((host, port), handler_cls)
    server.daemon_threads = True
    server.console_ctx = ctx  # type: ignore[attr-defined]
    return server


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="DOSO OTA 管理台本地服务")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=8190)
    parser.add_argument("--config", type=Path, help="自定义本地配置文件路径")
    parser.add_argument(
        "--open",
        dest="open_browser",
        action="store_true",
        default=bool(getattr(sys, "frozen", False)),
        help="启动后自动打开浏览器",
    )
    parser.add_argument("--no-open", dest="open_browser", action="store_false", help="启动时不自动打开浏览器")
    parser.add_argument("--allow-remote", action="store_true", help="允许非回环 Host 访问（仅反向代理场景）")
    args = parser.parse_args(argv)

    url = f"http://{args.host}:{args.port}/"
    if args.host == "127.0.0.1" and is_port_listening(args.host, args.port):
        print(f"DOSO OTA 管理台已在运行: {url}")
        if args.open_browser:
            webbrowser.open(url)
        return 0

    server = create_server(
        host=args.host,
        port=args.port,
        config_path=args.config,
        allow_remote=args.allow_remote,
    )
    actual_port = server.server_address[1]
    actual_url = f"http://{args.host}:{actual_port}/"
    ctx_ref = getattr(server, "console_ctx", None)
    if ctx_ref is not None:
        ctx_ref.warmup_background()
    print(f"DOSO OTA 管理台已启动: {actual_url}", flush=True)
    if getattr(sys, "frozen", False):
        print("关闭此窗口即可停止本地服务。", flush=True)
    if args.open_browser:
        threading.Timer(0.35, lambda: webbrowser.open(actual_url)).start()
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        print("\n已停止 DOSO OTA 管理台")
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
