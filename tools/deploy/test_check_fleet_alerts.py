#!/usr/bin/env python3
"""Unit tests for tools/deploy/check-fleet-alerts.py (pure Python stdlib)."""

from __future__ import annotations

import http.server
import importlib.util
import json
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any

SCRIPT_PATH = Path(__file__).resolve().parent / "check-fleet-alerts.py"


def _load_module():
    spec = importlib.util.spec_from_file_location("check_fleet_alerts", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules["check_fleet_alerts"] = mod
    spec.loader.exec_module(mod)
    return mod


MOD = _load_module()


class _MockState:
    def __init__(self) -> None:
        self.voice_health_status = 200
        self.voice_health: dict[str, Any] = {
            "ok": True,
            "uptime_sec": 3600,
            "circuits": {"dashscope": {"state": "closed"}},
            "active_streams": {"total": 2, "max_total": 16},
        }
        self.voice_metrics: dict[str, Any] = {
            "uptime_sec": 3600,
            "upstream_errors": 0,
            "budget_blocked": 0,
            "daily_usage": {
                "total_tokens_today": 10_000,
                "total_cached_tokens_today": 2_000,
            },
        }
        self.ota_token = "ota-watchdog-test-token"
        self.ota_health_status = 200
        self.ota_health: dict[str, Any] = {"ready": True, "service": "doso-ota-release"}
        self.ota_rollouts: list[dict[str, Any]] = []
        self.ota_devices: list[dict[str, Any]] = [
            {"deviceId": "thunder-001", "model": "THUNDER 01", "ring": "canary", "enabled": True}
        ]
        self.ota_device_statuses: list[dict[str, Any]] = []
        self.ota_jobs: list[dict[str, Any]] = []
        self.webhook_received: list[dict[str, Any]] = []


def _start_mock_server(state: _MockState) -> tuple[http.server.ThreadingHTTPServer, str]:
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, fmt: str, *args: Any) -> None:  # noqa: D401
            return

        def _send_json(self, status: int, payload: Any) -> None:
            raw = json.dumps(payload).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def do_GET(self) -> None:  # noqa: N802
            path = self.path.split("?", 1)[0]
            if path == "/voice/healthz":
                self._send_json(state.voice_health_status, state.voice_health)
                return
            if path == "/metrics":
                self._send_json(200, state.voice_metrics)
                return
            if path == "/health":
                self._send_json(state.ota_health_status, state.ota_health)
                return
            if path.startswith("/v1/"):
                auth = self.headers.get("Authorization", "")
                if state.ota_token and auth != f"Bearer {state.ota_token}":
                    self._send_json(401, {"error": "unauthorized"})
                    return
                if path == "/v1/rollouts":
                    self._send_json(200, state.ota_rollouts)
                    return
                if path == "/v1/devices":
                    self._send_json(200, state.ota_devices)
                    return
                if path == "/v1/devices/status":
                    self._send_json(200, state.ota_device_statuses)
                    return
                if path == "/v1/jobs":
                    self._send_json(200, state.ota_jobs)
                    return
            self._send_json(404, {"error": "not_found"})

        def do_POST(self) -> None:  # noqa: N802
            length = int(self.headers.get("Content-Length", "0") or "0")
            body = self.rfile.read(length)
            parsed = json.loads(body.decode("utf-8"))
            state.webhook_received.append({"path": self.path, "body": parsed})
            self._send_json(200, {"ok": True})

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://127.0.0.1:{port}"


class CheckFleetAlertsTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.state_file = Path(self.tmp.name) / "alerts.state.json"
        self.mock = _MockState()
        self.server, self.base_url = _start_mock_server(self.mock)

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.tmp.cleanup()

    def _make_args(self, extra: list[str] | None = None):
        argv = [
            "--voice-url",
            self.base_url,
            "--ota-url",
            self.base_url,
            "--ota-token",
            self.mock.ota_token,
            "--webhook-url",
            f"{self.base_url}/hook/generic",
            "--state-file",
            str(self.state_file),
            "--cooldown-sec",
            "900",
        ]
        if extra:
            argv.extend(extra)
        return MOD.build_parser().parse_args(argv)

    def test_healthy_fleet_ok(self) -> None:
        args = self._make_args()
        rc, report = MOD.run_check(args, now_sec=1_700_000_000.0)
        self.assertEqual(rc, 0)
        self.assertTrue(report["ok"])
        self.assertEqual(report["alerts"], [])
        self.assertEqual(self.mock.webhook_received, [])
        self.assertTrue(report["voice"]["healthy"])
        self.assertTrue(report["ota"]["healthy"])

    def test_circuit_breaker_alert_fires(self) -> None:
        self.mock.ota_rollouts = [
            {
                "rolloutId": "ro-bad-1",
                "releaseId": "rel-bad-1.1.0",
                "status": "paused_circuit_open",
                "circuitOpenReason": "circuit_open: failures=1/1 triggered by thunder-001 (rolled_back)",
                "circuitBreakerState": {"open": True, "failureCount": 1, "totalEvaluated": 1},
            }
        ]
        rc, report = MOD.run_check(self._make_args(), now_sec=1_700_000_000.0)
        self.assertEqual(rc, 2)
        self.assertFalse(report["ok"])
        keys = [a["key"] for a in report["alerts"]]
        self.assertIn("ota:circuit_breaker_open:ro-bad-1", keys)
        self.assertEqual(len(self.mock.webhook_received), 1)
        self.assertTrue(report["webhook"]["sent"])

    def test_recovery_required_and_rolled_back_spike_alerts(self) -> None:
        now = 1_700_000_000.0
        self.mock.ota_device_statuses = [
            {
                "deviceId": "thunder-009",
                "localJob": {"jobId": "job-9", "phase": "recovery_required"},
            }
        ]
        self.mock.ota_jobs = [
            {"jobId": "job-1", "deviceId": "thunder-001", "phase": "rolled_back", "updatedAtMs": int((now - 60) * 1000)},
            {"jobId": "job-2", "deviceId": "thunder-002", "phase": "rolled_back", "updatedAtMs": int((now - 30) * 1000)},
        ]
        rc, report = MOD.run_check(self._make_args(), now_sec=now)
        self.assertEqual(rc, 2)
        keys = {a["key"] for a in report["alerts"]}
        self.assertIn("ota:device_recovery_required:thunder-009", keys)
        self.assertIn("ota:rolled_back_spike", keys)
        self.assertEqual(report["ota"]["recovery_required_devices"], ["thunder-009"])
        self.assertEqual(report["ota"]["rolled_back_jobs"], 2)
        self.assertEqual(len(self.mock.webhook_received), 1)

    def test_voice_upstream_errors_saturation_and_budget_alerts(self) -> None:
        self.mock.voice_health["active_streams"] = {"total": 14, "max_total": 16}  # 87.5% >= 80%
        self.mock.voice_health["circuits"] = {"dashscope": {"state": "open", "open_remaining_sec": 25}}
        self.mock.voice_metrics["upstream_errors"] = 9
        self.mock.voice_metrics["daily_usage"]["total_tokens_today"] = 450_000  # 90% of 500k
        rc, report = MOD.run_check(self._make_args(), now_sec=1_700_000_000.0)
        self.assertEqual(rc, 2)
        keys = {a["key"] for a in report["alerts"]}
        self.assertIn("voice:upstream_errors", keys)
        self.assertIn("voice:stream_saturation", keys)
        self.assertIn("voice:daily_token_budget", keys)
        self.assertIn("voice:circuit_open:dashscope", keys)

        # Second run with same upstream_errors=9 -> delta=0, so upstream_errors clears!
        self.mock.voice_health["active_streams"] = {"total": 1, "max_total": 16}
        self.mock.voice_health["circuits"] = {"dashscope": {"state": "closed"}}
        self.mock.voice_metrics["daily_usage"]["total_tokens_today"] = 10_000
        rc2, report2 = MOD.run_check(self._make_args(), now_sec=1_700_000_060.0)
        self.assertEqual(rc2, 0)
        self.assertEqual(report2["voice"]["upstream_errors_delta"], 0)

    def test_cooldown_deduplication_and_expiry(self) -> None:
        self.mock.ota_rollouts = [
            {"rolloutId": "ro-cb", "releaseId": "rel-1", "status": "paused_circuit_open"}
        ]
        t0 = 1_700_000_000.0

        # 1st run -> notifies webhook
        rc1, r1 = MOD.run_check(self._make_args(), now_sec=t0)
        self.assertEqual(rc1, 2)
        self.assertEqual(len(r1["notified_alerts"]), 1)
        self.assertEqual(len(r1["suppressed_alerts"]), 0)
        self.assertEqual(len(self.mock.webhook_received), 1)

        # 2nd run within 900s cooldown -> suppressed, no webhook POST
        rc2, r2 = MOD.run_check(self._make_args(), now_sec=t0 + 120.0)
        self.assertEqual(rc2, 2)
        self.assertEqual(len(r2["notified_alerts"]), 0)
        self.assertEqual(len(r2["suppressed_alerts"]), 1)
        self.assertEqual(len(self.mock.webhook_received), 1)

        # 3rd run within cooldown with a NEW device alert -> notifies only new alert
        self.mock.ota_devices.append({"deviceId": "thunder-err", "phase": "recovery_required"})
        rc3, r3 = MOD.run_check(self._make_args(), now_sec=t0 + 240.0)
        self.assertEqual(rc3, 2)
        self.assertEqual([a["key"] for a in r3["notified_alerts"]], ["ota:device_recovery_required:thunder-err"])
        self.assertEqual([a["key"] for a in r3["suppressed_alerts"]], ["ota:circuit_breaker_open:ro-cb"])
        self.assertEqual(len(self.mock.webhook_received), 2)

        # 4th run after cooldown expires (>= 900s since t0) -> ro-cb notifies again!
        rc4, r4 = MOD.run_check(self._make_args(), now_sec=t0 + 950.0)
        self.assertEqual(rc4, 2)
        self.assertEqual([a["key"] for a in r4["notified_alerts"]], ["ota:circuit_breaker_open:ro-cb"])
        self.assertEqual(len(self.mock.webhook_received), 3)

    def test_dry_run_and_webhook_formats(self) -> None:
        self.mock.ota_rollouts = [
            {"rolloutId": "ro-dry", "releaseId": "rel-dry", "status": "paused_circuit_open"}
        ]
        rc, report = MOD.run_check(
            self._make_args(["--dry-run", "--webhook-type", "feishu"]),
            now_sec=1_700_000_000.0,
        )
        self.assertEqual(rc, 2)
        self.assertEqual(self.mock.webhook_received, [])
        self.assertFalse(self.state_file.exists())
        preview = report["webhook"]["payload_preview"]
        self.assertEqual(preview["msg_type"], "text")
        self.assertIn("ro-dry", preview["content"]["text"])

        self.assertEqual(MOD.detect_webhook_type("https://open.feishu.cn/open-apis/bot/v2/hook/x"), "feishu")
        self.assertEqual(MOD.detect_webhook_type("https://oapi.dingtalk.com/robot/send?access_token=x"), "dingtalk")
        self.assertEqual(MOD.detect_webhook_type("https://hooks.example.com/alert"), "generic")

        dt_payload = MOD.build_webhook_payload(
            "dingtalk",
            [MOD.AlertItem("k", "ota", "critical", "boom")],
            timestamp="2026-12-04T00:00:00Z",
        )
        self.assertEqual(dt_payload["msgtype"], "text")
        self.assertIn("boom", dt_payload["text"]["content"])

    def test_service_down_alerts(self) -> None:
        # Allocate an unused ephemeral port by binding and immediately closing a server
        unused_srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), http.server.BaseHTTPRequestHandler)
        dead_port = unused_srv.server_address[1]
        unused_srv.server_close()
        dead_url = f"http://127.0.0.1:{dead_port}"
        args = MOD.build_parser().parse_args(
            [
                "--voice-url",
                dead_url,
                "--ota-url",
                dead_url,
                "--timeout-sec",
                "1.0",
                "--state-file",
                str(self.state_file),
            ]
        )
        rc, report = MOD.run_check(args, now_sec=1_700_000_000.0)
        self.assertEqual(rc, 2)
        keys = {a["key"] for a in report["alerts"]}
        self.assertIn("voice:gateway_down", keys)
        self.assertIn("ota:service_down", keys)

    def test_cli_json_and_zero_secret_leak(self) -> None:
        secret_tok = "super-secret-ota-token-xyz987"
        webhook_secret = "webhook-secret-999"
        self.mock.ota_token = secret_tok
        self.mock.ota_rollouts = [
            {"rolloutId": "ro-cli", "releaseId": "rel-cli", "status": "paused_circuit_open"}
        ]
        proc = subprocess.run(
            [
                sys.executable,
                str(SCRIPT_PATH),
                "--voice-url",
                self.base_url,
                "--ota-url",
                self.base_url,
                "--ota-token",
                secret_tok,
                "--webhook-url",
                f"{self.base_url}/hook?token={webhook_secret}",
                "--state-file",
                str(self.state_file),
                "--json",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 2)
        parsed = json.loads(proc.stdout)
        self.assertFalse(parsed["ok"])
        self.assertNotIn(secret_tok, proc.stdout + proc.stderr)
        self.assertNotIn(webhook_secret, proc.stdout + proc.stderr)
        self.assertEqual(len(self.mock.webhook_received), 1)


if __name__ == "__main__":
    unittest.main()
