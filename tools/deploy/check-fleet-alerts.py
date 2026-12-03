#!/usr/bin/env python3
"""Unified fleet alert watchdog for doso-voice-gateway and doso-ota-release.

Monitors both cloud services in a single cron / systemd timer invocation:
  - doso-voice-gateway: /voice/healthz, /metrics (service down, open circuit breakers,
    audio stream saturation, upstream_errors delta, daily token budget / budget_blocked)
  - doso-ota-release: /health, /v1/rollouts, /v1/devices, /v1/devices/status, /v1/jobs
    (service down, paused_circuit_open rollouts, recovery_required devices, rolled_back spikes)

Pure Python 3 stdlib. Supports Feishu, DingTalk, and Generic JSON webhooks with
per-alert-key state-file cooldown deduplication, --dry-run, and --json output.
"""

from __future__ import annotations

import argparse
import dataclasses
import datetime as dt
import json
import os
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

DEFAULT_VOICE_URL = "http://127.0.0.1:8150"
DEFAULT_OTA_URL = "http://127.0.0.1:8140"
DEFAULT_STATE_FILE = "/run/doso-fleet-alerts.state.json"
DEFAULT_COOLDOWN_SEC = 900


@dataclasses.dataclass(frozen=True)
class AlertItem:
    key: str
    service: str
    severity: str  # "critical" | "warning"
    message: str

    def to_dict(self) -> dict[str, str]:
        return {
            "key": self.key,
            "service": self.service,
            "severity": self.severity,
            "message": self.message,
        }


def _env_float(name: str, default: float) -> float:
    raw = os.environ.get(name, "").strip()
    if not raw:
        return default
    try:
        return float(raw)
    except ValueError:
        return default


def _env_int(name: str, default: int) -> int:
    raw = os.environ.get(name, "").strip()
    if not raw:
        return default
    try:
        return int(raw)
    except ValueError:
        return default


def _is_loopback_url(url: str) -> bool:
    try:
        host = (urllib.parse.urlparse(url).hostname or "").lower()
    except ValueError:
        return False
    return host in ("127.0.0.1", "localhost", "::1")


def _open_url(req: urllib.request.Request, timeout_sec: float):
    if _is_loopback_url(req.full_url):
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        return opener.open(req, timeout=timeout_sec)
    return urllib.request.urlopen(req, timeout=timeout_sec)


def http_get_json(
    url: str,
    *,
    timeout_sec: float,
    bearer_token: str = "",
) -> tuple[int | None, Any, str | None]:
    """Perform an HTTP GET and decode JSON.

    Returns (status_code, parsed_json_or_none, error_message_or_none).
    Never includes bearer tokens in error messages.
    """
    headers = {"Accept": "application/json", "User-Agent": "doso-fleet-watchdog/1"}
    if bearer_token:
        headers["Authorization"] = f"Bearer {bearer_token}"
    req = urllib.request.Request(url, headers=headers, method="GET")
    try:
        with _open_url(req, timeout_sec) as resp:
            status = getattr(resp, "status", 200)
            raw = resp.read()
    except urllib.error.HTTPError as exc:
        return exc.code, None, f"HTTP {exc.code}"
    except Exception as exc:  # noqa: BLE001
        return None, None, f"{type(exc).__name__}: {exc}"

    try:
        parsed = json.loads(raw.decode("utf-8"))
    except Exception as exc:  # noqa: BLE001
        return status, None, f"invalid JSON ({exc})"
    return status, parsed, None


def detect_webhook_type(webhook_url: str, configured_type: str = "auto") -> str:
    wt = (configured_type or "auto").strip().lower()
    if wt in ("feishu", "dingtalk", "generic"):
        return wt
    low = (webhook_url or "").lower()
    if "feishu.cn" in low or "larksuite.com" in low:
        return "feishu"
    if "dingtalk.com" in low:
        return "dingtalk"
    return "generic"


def build_webhook_payload(
    webhook_type: str,
    alerts: list[AlertItem],
    *,
    timestamp: str,
) -> dict[str, Any]:
    severities = [a.severity for a in alerts]
    max_sev = "critical" if "critical" in severities else "warning"
    lines = [f"[DOSO Fleet Alert] ({max_sev.upper()}, {len(alerts)} active)"]
    for item in alerts:
        lines.append(f"- [{item.service}/{item.severity}] {item.message}")
    summary = "\n".join(lines)

    if webhook_type == "feishu":
        return {"msg_type": "text", "content": {"text": summary}}
    if webhook_type == "dingtalk":
        return {"msgtype": "text", "text": {"content": summary}}
    return {
        "service": "doso-fleet-watchdog",
        "severity": max_sev,
        "timestamp": timestamp,
        "alert_count": len(alerts),
        "message": summary,
        "alerts": [a.to_dict() for a in alerts],
    }


def post_webhook(
    webhook_url: str,
    payload: dict[str, Any],
    *,
    timeout_sec: float,
) -> str | None:
    """POST JSON payload to webhook URL. Returns error string on failure or None on success."""
    body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    req = urllib.request.Request(
        webhook_url,
        data=body,
        headers={
            "Content-Type": "application/json",
            "User-Agent": "doso-fleet-watchdog/1",
        },
        method="POST",
    )
    try:
        with _open_url(req, timeout_sec) as resp:
            status = getattr(resp, "status", 200)
            if status >= 400:
                return f"webhook HTTP {status}"
    except urllib.error.HTTPError as exc:
        return f"webhook HTTP {exc.code}"
    except Exception as exc:  # noqa: BLE001
        return f"webhook {type(exc).__name__}: {exc}"
    return None


def load_state(state_path: Path) -> dict[str, Any]:
    if not state_path.is_file():
        return {"last_notified": {}, "voice": {}}
    try:
        data = json.loads(state_path.read_text(encoding="utf-8"))
        if not isinstance(data, dict):
            return {"last_notified": {}, "voice": {}}
        if not isinstance(data.get("last_notified"), dict):
            data["last_notified"] = {}
        if not isinstance(data.get("voice"), dict):
            data["voice"] = {}
        return data
    except Exception:  # noqa: BLE001
        return {"last_notified": {}, "voice": {}}


def save_state(state_path: Path, state: dict[str, Any]) -> None:
    state_path.parent.mkdir(parents=True, exist_ok=True)
    raw = json.dumps(state, ensure_ascii=False, indent=2, sort_keys=True) + "\n"
    fd, tmp_name = tempfile.mkstemp(
        dir=str(state_path.parent),
        prefix=f".{state_path.name}.",
        suffix=".tmp",
    )
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as fh:
            fh.write(raw)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp_name, state_path)
    except Exception:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def check_voice_gateway(
    base_url: str,
    *,
    timeout_sec: float,
    stream_pct_threshold: float,
    err_delta_threshold: int,
    daily_token_budget: int,
    token_budget_pct: float,
    budget_blocked_delta_threshold: int,
    prev_voice_state: dict[str, Any],
) -> tuple[dict[str, Any], list[AlertItem], dict[str, Any]]:
    alerts: list[AlertItem] = []
    base = base_url.rstrip("/")
    summary: dict[str, Any] = {
        "checked": True,
        "healthy": True,
        "url": base,
    }
    next_voice_state = dict(prev_voice_state)

    status, health, err = http_get_json(f"{base}/voice/healthz", timeout_sec=timeout_sec)
    if err is not None or status != 200 or not isinstance(health, dict):
        summary["healthy"] = False
        summary["error"] = err or f"HTTP {status}"
        alerts.append(
            AlertItem(
                key="voice:gateway_down",
                service="voice",
                severity="critical",
                message=f"doso-voice-gateway unreachable at {base}/voice/healthz ({summary['error']})",
            )
        )
        return summary, alerts, next_voice_state

    if not health.get("ok"):
        summary["healthy"] = False
        alerts.append(
            AlertItem(
                key="voice:healthz_not_ok",
                service="voice",
                severity="critical",
                message="doso-voice-gateway /voice/healthz reported ok=false",
            )
        )

    uptime_sec = int(health.get("uptime_sec") or 0)
    summary["uptime_sec"] = uptime_sec

    circuits = health.get("circuits")
    if isinstance(circuits, dict):
        for name, info in sorted(circuits.items()):
            if isinstance(info, dict) and str(info.get("state", "")).lower() == "open":
                rem = info.get("open_remaining_sec")
                alerts.append(
                    AlertItem(
                        key=f"voice:circuit_open:{name}",
                        service="voice",
                        severity="critical",
                        message=f"voice upstream circuit OPEN for {name} (remaining={rem}s)",
                    )
                )

    streams = health.get("active_streams")
    if isinstance(streams, dict):
        cur = int(streams.get("total") or 0)
        cap = int(streams.get("max_total") or 0)
        pct = (cur * 100.0 / cap) if cap > 0 else 0.0
        summary["active_streams"] = {"total": cur, "max_total": cap, "percent": round(pct, 1)}
        if cap > 0 and pct >= stream_pct_threshold:
            alerts.append(
                AlertItem(
                    key="voice:stream_saturation",
                    service="voice",
                    severity="warning" if pct < 95.0 else "critical",
                    message=f"voice audio streams saturated: {cur}/{cap} ({pct:.1f}% >= {stream_pct_threshold:.0f}%)",
                )
            )

    m_status, metrics, m_err = http_get_json(f"{base}/metrics", timeout_sec=timeout_sec)
    if m_err is not None or m_status != 200 or not isinstance(metrics, dict):
        alerts.append(
            AlertItem(
                key="voice:metrics_unreachable",
                service="voice",
                severity="warning",
                message=f"doso-voice-gateway /metrics unreachable ({m_err or f'HTTP {m_status}'})",
            )
        )
    else:
        up_err = int(metrics.get("upstream_errors") or 0)
        budget_blocked = int(metrics.get("budget_blocked") or 0)
        prev_uptime = int(prev_voice_state.get("uptime_sec") or 0)
        prev_up_err = int(prev_voice_state.get("upstream_errors") or 0)
        prev_budget_blocked = int(prev_voice_state.get("budget_blocked") or 0)

        restarted = (uptime_sec < prev_uptime) or (up_err < prev_up_err)
        err_delta = up_err if restarted else (up_err - prev_up_err)
        blocked_delta = (
            budget_blocked
            if (uptime_sec < prev_uptime or budget_blocked < prev_budget_blocked)
            else (budget_blocked - prev_budget_blocked)
        )

        summary["upstream_errors"] = up_err
        summary["upstream_errors_delta"] = err_delta
        summary["budget_blocked"] = budget_blocked
        summary["budget_blocked_delta"] = blocked_delta

        next_voice_state["uptime_sec"] = uptime_sec
        next_voice_state["upstream_errors"] = up_err
        next_voice_state["budget_blocked"] = budget_blocked

        if err_delta_threshold > 0 and err_delta >= err_delta_threshold:
            alerts.append(
                AlertItem(
                    key="voice:upstream_errors",
                    service="voice",
                    severity="critical",
                    message=(
                        f"voice upstream_errors spike: +{err_delta} "
                        f"(total={up_err}, threshold={err_delta_threshold})"
                    ),
                )
            )

        if budget_blocked_delta_threshold > 0 and blocked_delta >= budget_blocked_delta_threshold:
            alerts.append(
                AlertItem(
                    key="voice:budget_blocked",
                    service="voice",
                    severity="warning",
                    message=(
                        f"voice requests blocked by daily budget: +{blocked_delta} "
                        f"(total={budget_blocked})"
                    ),
                )
            )

        daily = metrics.get("daily_usage")
        if isinstance(daily, dict):
            tokens_today = int(daily.get("total_tokens_today") or 0)
            cached_today = int(daily.get("total_cached_tokens_today") or 0)
            summary["daily_tokens_today"] = tokens_today
            summary["daily_cached_tokens_today"] = cached_today
            if daily_token_budget > 0:
                usage_pct = tokens_today * 100.0 / daily_token_budget
                summary["daily_token_budget_percent"] = round(usage_pct, 1)
                if usage_pct >= token_budget_pct:
                    alerts.append(
                        AlertItem(
                            key="voice:daily_token_budget",
                            service="voice",
                            severity="warning" if usage_pct < 100.0 else "critical",
                            message=(
                                f"voice daily token usage high: {tokens_today}/{daily_token_budget} "
                                f"({usage_pct:.1f}% >= {token_budget_pct:.0f}%)"
                            ),
                        )
                    )

    if alerts:
        summary["healthy"] = False
    return summary, alerts, next_voice_state


def _extract_phase_from_device(dev: dict[str, Any]) -> str | None:
    for key in ("phase", "status", "otaPhase"):
        val = dev.get(key)
        if isinstance(val, str) and val.strip():
            return val.strip().lower()
    local_job = dev.get("localJob") or dev.get("local_job")
    if isinstance(local_job, dict):
        phase = local_job.get("phase")
        if isinstance(phase, str) and phase.strip():
            return phase.strip().lower()
    return None


def check_ota_release(
    base_url: str,
    *,
    ota_token: str,
    timeout_sec: float,
    rollback_spike_threshold: int,
    rollback_window_sec: int,
    now_sec: float,
) -> tuple[dict[str, Any], list[AlertItem]]:
    alerts: list[AlertItem] = []
    base = base_url.rstrip("/")
    summary: dict[str, Any] = {
        "checked": True,
        "healthy": True,
        "url": base,
    }

    h_status, health, h_err = http_get_json(f"{base}/health", timeout_sec=timeout_sec)
    if h_err is not None or h_status != 200 or not isinstance(health, dict):
        summary["healthy"] = False
        summary["error"] = h_err or f"HTTP {h_status}"
        alerts.append(
            AlertItem(
                key="ota:service_down",
                service="ota",
                severity="critical",
                message=f"doso-ota-release unreachable at {base}/health ({summary['error']})",
            )
        )
        return summary, alerts

    if not health.get("ready", False):
        summary["healthy"] = False
        alerts.append(
            AlertItem(
                key="ota:not_ready",
                service="ota",
                severity="critical",
                message="doso-ota-release /health reported ready=false",
            )
        )

    recovery_devices: set[str] = set()
    circuit_open_rollouts: list[str] = []
    rollout_rolled_back_count = 0

    r_status, rollouts, r_err = http_get_json(
        f"{base}/v1/rollouts",
        timeout_sec=timeout_sec,
        bearer_token=ota_token,
    )
    if r_err is not None or r_status != 200 or not isinstance(rollouts, list):
        alerts.append(
            AlertItem(
                key="ota:rollouts_unreachable",
                service="ota",
                severity="warning",
                message=f"doso-ota-release /v1/rollouts check failed ({r_err or f'HTTP {r_status}'})",
            )
        )
    else:
        summary["rollouts_total"] = len(rollouts)
        for ro in rollouts:
            if not isinstance(ro, dict):
                continue
            rid = str(ro.get("rolloutId") or ro.get("rollout_id") or "unknown")
            rel_id = str(ro.get("releaseId") or ro.get("release_id") or "unknown")
            ro_status = str(ro.get("status") or "").lower()
            cb = ro.get("circuitBreakerState") or ro.get("circuit_breaker_state") or {}
            cb_open = isinstance(cb, dict) and bool(cb.get("open"))
            if ro_status == "paused_circuit_open" or cb_open:
                circuit_open_rollouts.append(rid)
                reason = (
                    (cb.get("reason") if isinstance(cb, dict) else None)
                    or ro.get("circuitOpenReason")
                    or ro.get("circuit_open_reason")
                    or "circuit_breaker_tripped"
                )
                alerts.append(
                    AlertItem(
                        key=f"ota:circuit_breaker_open:{rid}",
                        service="ota",
                        severity="critical",
                        message=f"OTA rollout '{rid}' (release={rel_id}) is paused_circuit_open: {reason}",
                    )
                )

            dev_states = ro.get("deviceStates") or ro.get("device_states")
            if isinstance(dev_states, dict):
                for dev_id, st in dev_states.items():
                    if not isinstance(st, dict):
                        continue
                    phase = str(st.get("phase") or "").lower()
                    if phase == "recovery_required":
                        recovery_devices.add(str(dev_id))
                    elif phase == "rolled_back":
                        rollout_rolled_back_count += 1

    d_status, devices, d_err = http_get_json(
        f"{base}/v1/devices",
        timeout_sec=timeout_sec,
        bearer_token=ota_token,
    )
    if d_err is not None or d_status != 200 or not isinstance(devices, list):
        alerts.append(
            AlertItem(
                key="ota:devices_unreachable",
                service="ota",
                severity="warning",
                message=f"doso-ota-release /v1/devices check failed ({d_err or f'HTTP {d_status}'})",
            )
        )
    else:
        summary["devices_total"] = len(devices)
        for dev in devices:
            if not isinstance(dev, dict):
                continue
            dev_id = str(dev.get("deviceId") or dev.get("device_id") or "unknown")
            if _extract_phase_from_device(dev) == "recovery_required":
                recovery_devices.add(dev_id)

    # Query /v1/devices/status (real doso-ota-release telemetry endpoint; tolerate 404 on minimal mocks)
    ds_status, dev_statuses, ds_err = http_get_json(
        f"{base}/v1/devices/status",
        timeout_sec=timeout_sec,
        bearer_token=ota_token,
    )
    if ds_err is None and ds_status == 200 and isinstance(dev_statuses, list):
        summary["device_statuses_total"] = len(dev_statuses)
        for rec in dev_statuses:
            if not isinstance(rec, dict):
                continue
            dev_id = str(rec.get("deviceId") or rec.get("device_id") or "unknown")
            if _extract_phase_from_device(rec) == "recovery_required":
                recovery_devices.add(dev_id)

    # Query /v1/jobs (real doso-ota-release jobs ledger; tolerate 404 on minimal mocks)
    rolled_back_jobs = 0
    jobs_checked = False
    j_status, jobs, j_err = http_get_json(
        f"{base}/v1/jobs?limit=200",
        timeout_sec=timeout_sec,
        bearer_token=ota_token,
    )
    if j_err is None and j_status == 200 and isinstance(jobs, list):
        jobs_checked = True
        cutoff_ms = int((now_sec - rollback_window_sec) * 1000) if rollback_window_sec > 0 else 0
        latest_device_phase: dict[str, tuple[int, str]] = {}
        for job in jobs:
            if not isinstance(job, dict):
                continue
            phase = str(job.get("phase") or "").lower()
            dev_id = str(job.get("deviceId") or job.get("device_id") or "")
            ts_ms = int(
                job.get("updatedAtMs")
                or job.get("updated_at_ms")
                or job.get("createdAtMs")
                or job.get("created_at_ms")
                or 0
            )
            if dev_id:
                prev = latest_device_phase.get(dev_id)
                if prev is None or ts_ms >= prev[0]:
                    latest_device_phase[dev_id] = (ts_ms, phase)
            if phase == "rolled_back":
                if ts_ms == 0 or cutoff_ms == 0 or ts_ms >= cutoff_ms:
                    rolled_back_jobs += 1
        for dev_id, (_, latest_phase) in latest_device_phase.items():
            if latest_phase == "recovery_required":
                recovery_devices.add(dev_id)
    else:
        rolled_back_jobs = rollout_rolled_back_count

    for dev_id in sorted(recovery_devices):
        alerts.append(
            AlertItem(
                key=f"ota:device_recovery_required:{dev_id}",
                service="ota",
                severity="critical",
                message=f"OTA device '{dev_id}' is in recovery_required state (manual recovery needed)",
            )
        )

    if rollback_spike_threshold > 0 and rolled_back_jobs >= rollback_spike_threshold:
        alerts.append(
            AlertItem(
                key="ota:rolled_back_spike",
                service="ota",
                severity="critical",
                message=(
                    f"OTA rolled_back job spike: {rolled_back_jobs} jobs "
                    f"(threshold={rollback_spike_threshold}, window={rollback_window_sec}s)"
                ),
            )
        )

    summary["circuit_open_rollouts"] = sorted(circuit_open_rollouts)
    summary["recovery_required_devices"] = sorted(recovery_devices)
    summary["rolled_back_jobs"] = rolled_back_jobs
    summary["jobs_endpoint_checked"] = jobs_checked
    if alerts:
        summary["healthy"] = False
    return summary, alerts


def apply_cooldown(
    alerts: list[AlertItem],
    last_notified: dict[str, Any],
    *,
    now_sec: float,
    cooldown_sec: int,
) -> tuple[list[AlertItem], list[AlertItem], dict[str, float]]:
    to_notify: list[AlertItem] = []
    suppressed: list[AlertItem] = []
    updated_map: dict[str, float] = {}

    prune_after = max(cooldown_sec * 4, 86400)
    for k, ts in last_notified.items():
        try:
            ts_f = float(ts)
        except (TypeError, ValueError):
            continue
        if (now_sec - ts_f) <= prune_after:
            updated_map[str(k)] = ts_f

    for alert in alerts:
        prev_ts = updated_map.get(alert.key)
        if prev_ts is not None and cooldown_sec > 0 and (now_sec - prev_ts) < cooldown_sec:
            suppressed.append(alert)
        else:
            to_notify.append(alert)
            updated_map[alert.key] = now_sec

    return to_notify, suppressed, updated_map


def run_check(
    args: argparse.Namespace,
    *,
    now_sec: float | None = None,
) -> tuple[int, dict[str, Any]]:
    now = time.time() if now_sec is None else float(now_sec)
    timestamp = dt.datetime.fromtimestamp(now, tz=dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    state_path = Path(args.state_file)
    state = load_state(state_path)

    all_alerts: list[AlertItem] = []
    voice_summary: dict[str, Any] = {"checked": False, "healthy": True}
    ota_summary: dict[str, Any] = {"checked": False, "healthy": True}
    next_voice_state = dict(state.get("voice") or {})

    if not args.skip_voice:
        voice_summary, v_alerts, next_voice_state = check_voice_gateway(
            args.voice_url,
            timeout_sec=args.timeout_sec,
            stream_pct_threshold=args.voice_stream_pct,
            err_delta_threshold=args.voice_err_delta,
            daily_token_budget=args.voice_daily_token_budget,
            token_budget_pct=args.voice_token_budget_pct,
            budget_blocked_delta_threshold=args.voice_budget_blocked_delta,
            prev_voice_state=next_voice_state,
        )
        all_alerts.extend(v_alerts)

    if not args.skip_ota:
        ota_summary, o_alerts = check_ota_release(
            args.ota_url,
            ota_token=args.ota_token,
            timeout_sec=args.timeout_sec,
            rollback_spike_threshold=args.ota_rollback_spike,
            rollback_window_sec=args.ota_rollback_window_sec,
            now_sec=now,
        )
        all_alerts.extend(o_alerts)

    to_notify, suppressed, next_last_notified = apply_cooldown(
        all_alerts,
        state.get("last_notified") or {},
        now_sec=now,
        cooldown_sec=args.cooldown_sec,
    )

    webhook_url = (args.webhook_url or "").strip()
    wtype = detect_webhook_type(webhook_url, args.webhook_type)
    webhook_info: dict[str, Any] = {
        "configured": bool(webhook_url),
        "type": wtype,
        "dry_run": bool(args.dry_run),
        "sent": False,
        "error": None,
    }

    if to_notify:
        payload = build_webhook_payload(wtype, to_notify, timestamp=timestamp)
        if args.dry_run:
            webhook_info["payload_preview"] = payload
        elif webhook_url:
            err = post_webhook(webhook_url, payload, timeout_sec=args.timeout_sec)
            if err is None:
                webhook_info["sent"] = True
            else:
                webhook_info["error"] = err

    if not args.dry_run:
        next_state = {
            "last_notified": next_last_notified if webhook_info["error"] is None else (state.get("last_notified") or {}),
            "voice": next_voice_state,
        }
        try:
            save_state(state_path, next_state)
        except OSError as exc:
            webhook_info["state_save_error"] = str(exc)

    ok = len(all_alerts) == 0
    report: dict[str, Any] = {
        "ok": ok,
        "timestamp": timestamp,
        "voice": voice_summary,
        "ota": ota_summary,
        "alerts": [a.to_dict() for a in all_alerts],
        "notified_alerts": [a.to_dict() for a in to_notify],
        "suppressed_alerts": [a.to_dict() for a in suppressed],
        "webhook": webhook_info,
    }
    return (0 if ok else 2), report


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Unified fleet alert watchdog for doso-voice-gateway and doso-ota-release",
    )
    p.add_argument(
        "--voice-url",
        default=os.environ.get("DOSO_VOICE_LOCAL_URL", DEFAULT_VOICE_URL),
        help="Base URL for doso-voice-gateway (default: http://127.0.0.1:8150)",
    )
    p.add_argument(
        "--ota-url",
        default=os.environ.get("DOSO_OTA_RELEASE_URL", DEFAULT_OTA_URL),
        help="Base URL for doso-ota-release (default: http://127.0.0.1:8140)",
    )
    p.add_argument(
        "--ota-token",
        default=os.environ.get("DOSO_RELEASE_API_TOKEN", ""),
        help="Bearer token for doso-ota-release API (default: $DOSO_RELEASE_API_TOKEN)",
    )
    p.add_argument("--skip-voice", action="store_true", help="Skip doso-voice-gateway checks")
    p.add_argument("--skip-ota", action="store_true", help="Skip doso-ota-release checks")
    p.add_argument(
        "--timeout-sec",
        type=float,
        default=_env_float("DOSO_ALERT_HTTP_TIMEOUT_SEC", 5.0),
        help="HTTP request timeout in seconds (default: 5.0)",
    )
    p.add_argument(
        "--voice-stream-pct",
        type=float,
        default=_env_float("DOSO_VOICE_ALERT_STREAM_PCT", 80.0),
        help="Voice active audio stream saturation alert percentage (default: 80)",
    )
    p.add_argument(
        "--voice-err-delta",
        type=int,
        default=_env_int("DOSO_VOICE_ALERT_ERR_DELTA", 5),
        help="Voice upstream_errors delta threshold (default: 5)",
    )
    p.add_argument(
        "--voice-daily-token-budget",
        type=int,
        default=_env_int("DOSO_VOICE_ALERT_DAILY_TOKEN_BUDGET", 500_000),
        help="Voice daily token budget for alert percentage calculation (default: 500000)",
    )
    p.add_argument(
        "--voice-token-budget-pct",
        type=float,
        default=_env_float("DOSO_VOICE_ALERT_TOKEN_BUDGET_PCT", 80.0),
        help="Voice daily token budget alert percentage (default: 80)",
    )
    p.add_argument(
        "--voice-budget-blocked-delta",
        type=int,
        default=_env_int("DOSO_VOICE_ALERT_BUDGET_BLOCKED_DELTA", 1),
        help="Voice budget_blocked delta threshold (default: 1)",
    )
    p.add_argument(
        "--ota-rollback-spike",
        type=int,
        default=_env_int("DOSO_OTA_ALERT_ROLLBACK_SPIKE", 2),
        help="OTA rolled_back job count threshold within window (default: 2)",
    )
    p.add_argument(
        "--ota-rollback-window-sec",
        type=int,
        default=_env_int("DOSO_OTA_ALERT_ROLLBACK_WINDOW_SEC", 3600),
        help="OTA rollback spike lookback window in seconds (default: 3600)",
    )
    p.add_argument(
        "--webhook-url",
        default=os.environ.get("DOSO_ALERT_WEBHOOK_URL", ""),
        help="Alert webhook URL (Feishu / DingTalk / Generic)",
    )
    p.add_argument(
        "--webhook-type",
        choices=("auto", "feishu", "dingtalk", "generic"),
        default=os.environ.get("DOSO_ALERT_WEBHOOK_TYPE", "auto"),
        help="Webhook format (default: auto)",
    )
    p.add_argument(
        "--cooldown-sec",
        type=int,
        default=_env_int("DOSO_ALERT_COOLDOWN_SEC", DEFAULT_COOLDOWN_SEC),
        help="Per-alert deduplication cooldown in seconds (default: 900)",
    )
    p.add_argument(
        "--state-file",
        default=os.environ.get("DOSO_ALERT_STATE_FILE", DEFAULT_STATE_FILE),
        help="Path to state JSON file for cooldown and metric deltas",
    )
    p.add_argument(
        "--dry-run",
        action="store_true",
        help="Evaluate checks without posting webhook or mutating state file",
    )
    p.add_argument(
        "--json",
        action="store_true",
        help="Emit structured JSON report to stdout",
    )
    return p


def _format_human(report: dict[str, Any]) -> str:
    if report["ok"]:
        v = report["voice"]
        o = report["ota"]
        parts = ["OK"]
        if v.get("checked"):
            st = v.get("active_streams") or {}
            parts.append(
                f"voice(uptime={v.get('uptime_sec', 0)}s streams={st.get('total', 0)}/{st.get('max_total', 0)} "
                f"up_err={v.get('upstream_errors', 0)} tokens={v.get('daily_tokens_today', 0)})"
            )
        if o.get("checked"):
            parts.append(
                f"ota(rollouts={o.get('rollouts_total', 0)} devices={o.get('devices_total', 0)} "
                f"rolled_back={o.get('rolled_back_jobs', 0)})"
            )
        return " ".join(parts)

    lines = [
        f"ALERT active={len(report['alerts'])} notified={len(report['notified_alerts'])} "
        f"suppressed={len(report['suppressed_alerts'])}"
    ]
    for item in report["alerts"]:
        lines.append(f"  - [{item['service']}/{item['severity']}] {item['key']}: {item['message']}")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    rc, report = run_check(args)
    if args.json:
        print(json.dumps(report, ensure_ascii=False, indent=2))
    else:
        print(_format_human(report))
    return rc


if __name__ == "__main__":
    raise SystemExit(main())
