#!/usr/bin/env python3
"""Comprehensive unit tests for canonical board profiles and tools/provision/doso-provision.py."""

from __future__ import annotations

import http.server
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[2]
PROVISION_SCRIPT = REPO_ROOT / "tools" / "provision" / "doso-provision.py"
BOARD_PROFILES_DIR = REPO_ROOT / "board-profiles"


def load_provision_module():
    spec = importlib.util.spec_from_file_location("doso_provision", PROVISION_SCRIPT)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


PROVISION = load_provision_module()


def run_cli(
    argv: list[str],
    *,
    env_overrides: dict[str, str] | None = None,
) -> tuple[int, str, str]:
    env = os.environ.copy()
    if env_overrides:
        env.update(env_overrides)
    proc = subprocess.run(
        [sys.executable, str(PROVISION_SCRIPT), *argv],
        capture_output=True,
        text=True,
        encoding="utf-8",
        env=env,
        check=False,
        timeout=30,
    )
    return proc.returncode, proc.stdout, proc.stderr


class MockCloudState:
    def __init__(self) -> None:
        self.requests: list[dict[str, Any]] = []
        self.lock = threading.Lock()


def make_mock_handler(state: MockCloudState, expected_ota_tok: str, expected_gw_tok: str):
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def _handle(self, method: str) -> None:
            length = int(self.headers.get("Content-Length", "0") or "0")
            raw = self.rfile.read(length) if length > 0 else b""
            body = json.loads(raw.decode("utf-8")) if raw else None
            auth = self.headers.get("Authorization", "")
            with state.lock:
                state.requests.append(
                    {
                        "method": method,
                        "path": self.path,
                        "auth": auth,
                        "body": body,
                    }
                )

            if method == "PUT" and self.path.startswith("/ota/v1/devices/"):
                if auth != f"Bearer {expected_ota_tok}":
                    self._send_json(401, {"error": "unauthorized"})
                    return
                device_id = self.path.rsplit("/", 1)[-1]
                allowed_keys = {"model", "hardwareRevision", "enabled", "ring", "tags"}
                if not isinstance(body, dict) or set(body.keys()) - allowed_keys:
                    self._send_json(400, {"error": "unknown_fields"})
                    return
                self._send_json(200, {"deviceId": device_id, **body})
                return

            if method == "PUT" and (
                self.path.startswith("/voice/admin/v1/devices/") and self.path.endswith("/tenant")
            ):
                if auth != f"Bearer {expected_gw_tok}":
                    self._send_json(401, {"error": {"code": "unauthorized", "message": "bad token"}})
                    return
                parts = self.path.strip("/").split("/")
                device_id = parts[-2]
                tenant_id = (body or {}).get("tenant_id", "")
                self._send_json(
                    200,
                    {
                        "ok": True,
                        "device_id": device_id,
                        "tenant_id": tenant_id,
                        "etag": '"mock-etag-001"',
                        "backup_snapshot": "20261204-prev.json",
                        "resolved": {"ok": True, "device_id": device_id, "tenant_id": tenant_id},
                    },
                )
                return

            if method == "POST" and self.path == "/rpc/enroll-voice-identity":
                self._send_json(
                    200,
                    {"ok": True, "device_id": (body or {}).get("device_id"), "enrolled": True},
                )
                return

            self._send_json(404, {"error": f"unhandled {method} {self.path}"})

        def _send_json(self, code: int, payload: dict[str, Any]) -> None:
            data = json.dumps(payload).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_PUT(self) -> None:  # noqa: N802
            self._handle("PUT")

        def do_POST(self) -> None:  # noqa: N802
            self._handle("POST")

    return Handler


class TestBoardProfilesAndProvision(unittest.TestCase):
    def test_canonical_board_profiles_schema_and_lf(self) -> None:
        for board_id in ("rdk-s100p", "rk3588"):
            path = BOARD_PROFILES_DIR / f"{board_id}.json"
            self.assertTrue(path.is_file(), f"missing profile: {path}")
            raw_bytes = path.read_bytes()
            self.assertNotIn(b"\r", raw_bytes, f"{path} must use pure LF")
            profile = PROVISION.load_board_profile_file(path, strict_keys=True)
            self.assertEqual(profile["boardId"], board_id)
            self.assertEqual(profile["hardwareRevision"], board_id)
            self.assertEqual(profile["arch"], "aarch64")
            self.assertEqual(profile["compatibleHardwareRevisions"], [board_id, "arm64-universal"])
            self.assertEqual(profile["systemSlotBackend"], "userspace-only")
            self.assertTrue(profile["canInterface"])
            self.assertTrue(profile["audioDevice"])
            self.assertTrue(profile["notes"])

        # Ensure CLI script itself uses pure LF
        self.assertNotIn(b"\r", PROVISION_SCRIPT.read_bytes(), "doso-provision.py must use pure LF")

    def test_board_profile_validation_rejects_bad_schema(self) -> None:
        valid = PROVISION.load_board_profile_file(BOARD_PROFILES_DIR / "rk3588.json", strict_keys=True)
        bad_backend = dict(valid, systemSlotBackend="invalid-ab")
        with self.assertRaises(PROVISION.ProvisionError):
            PROVISION.validate_board_profile(bad_backend)

        missing_universal = dict(valid, compatibleHardwareRevisions=["rk3588"])
        with self.assertRaises(PROVISION.ProvisionError):
            PROVISION.validate_board_profile(missing_universal)

        extra_field = dict(valid, unexpectedField="x")
        with self.assertRaises(PROVISION.ProvisionError):
            PROVISION.validate_board_profile(extra_field, strict_keys=True)

    def test_robot_provision_both_boards_and_verify_pass(self) -> None:
        for board_id, expected_rt_cpus in (("rdk-s100p", "4,5"), ("rk3588", "6,7")):
            with self.subTest(board=board_id), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                root_dir = tmp_path / "sysroot"
                bundle_path = tmp_path / f"{board_id}-bundle.json"
                device_id = "11111111-2222-4333-8444-555555555555"

                rc, out, err = run_cli(
                    [
                        "--mode",
                        "robot",
                        "--root",
                        str(root_dir),
                        "--board",
                        board_id,
                        "--device-id",
                        device_id,
                        "--label",
                        f"unit-{board_id}",
                        "--ring",
                        "canary",
                        "--tenant-id",
                        "fudan_expo",
                        "--bundle-out",
                        str(bundle_path),
                    ]
                )
                self.assertEqual(rc, 0, f"robot mode failed: {err}")
                summary = json.loads(out)
                self.assertTrue(summary["ok"])
                self.assertEqual(summary["boardId"], board_id)
                self.assertEqual(summary["keyAction"]["deviceIdentity"], "created")
                self.assertEqual(summary["keyAction"]["healthSigning"], "created")
                self.assertNotIn("PRIVATE KEY", out)

                # Bundle has only public keys, never private keys
                bundle_raw = bundle_path.read_text(encoding="utf-8")
                self.assertNotIn("PRIVATE KEY", bundle_raw)
                bundle = json.loads(bundle_raw)
                self.assertEqual(bundle["deviceId"], device_id)
                self.assertEqual(bundle["hardwareRevision"], board_id)
                self.assertEqual(bundle["ring"], "canary")
                self.assertEqual(bundle["tenantId"], "fudan_expo")
                self.assertIn("-----BEGIN PUBLIC KEY-----", bundle["publicKeys"]["deviceIdentityPem"])
                self.assertIn("-----BEGIN PUBLIC KEY-----", bundle["publicKeys"]["healthSigningPem"])

                # Env checks
                ota_env = PROVISION.parse_env_file(root_dir / "etc" / "doso" / "ota.env")
                bs_env = PROVISION.parse_env_file(root_dir / "etc" / "doso" / "brainstem.env")
                voice_env = PROVISION.parse_env_file(root_dir / "etc" / "doso" / "voice.env")

                self.assertEqual(ota_env["DOSO_HARDWARE_REVISION"], board_id)
                self.assertEqual(ota_env["DOSO_BOARD_PROFILE"], "/etc/doso/board-profile.json")
                self.assertEqual(ota_env["DOSO_OTA_HEALTH_VERIFY_KEY"], "/etc/doso/health-signing.pub.pem")
                self.assertEqual(ota_env["DOSO_OTA_REQUIRE_ALL_MOTORS_ONLINE"], "1")
                self.assertEqual(ota_env["DOSO_OTA_REQUIRE_IMU_FRESH"], "1")
                self.assertEqual(ota_env["DOSO_OTA_CLOUD_URL"], "https://api.dosorobotics.com/ota")
                self.assertEqual(ota_env["DOSO_OTA_RING"], "canary")
                self.assertEqual(ota_env["DOSO_TENANT_ID"], "fudan_expo")

                self.assertEqual(bs_env["DOSO_POLICY_ADMIN_LISTEN"], "127.0.0.1:5054")
                self.assertEqual(bs_env["DOSO_HEALTH_SIGNING_KEY"], "/etc/doso/health-signing.key.pem")
                self.assertEqual(bs_env["DOSO_RT_CPUS"], expected_rt_cpus)
                self.assertEqual(bs_env["ASKME_ENDPOINT"], "http://127.0.0.1:8770")

                self.assertEqual(voice_env["DOSO_CLOUD_MODE"], "gateway")
                self.assertEqual(voice_env["DOSO_VOICE_GATEWAY_URL"], "https://api.dosorobotics.com/voice")
                self.assertEqual(
                    voice_env["DOSO_VOICE_TOKEN_URL"],
                    "https://api.dosorobotics.com/functions/v1/voice-token",
                )
                self.assertNotIn("DOSO_VOICE_VERSION", voice_env)
                for forbidden in ("DASHSCOPE_API_KEY", "HUOSHAN_ACCESS_TOKEN", "MOONSHOT_API_KEY"):
                    self.assertNotIn(forbidden, ota_env)
                    self.assertNotIn(forbidden, bs_env)
                    self.assertNotIn(forbidden, voice_env)

                # Pure LF on all generated files
                for rel in (
                    "etc/doso/board-profile.json",
                    "etc/doso/ota.env",
                    "etc/doso/brainstem.env",
                    "etc/doso/voice.env",
                ):
                    self.assertNotIn(b"\r", (root_dir / rel).read_bytes())

                # Verify mode PASS on clean provision
                v_rc, v_out, v_err = run_cli(["--mode", "verify", "--root", str(root_dir)])
                self.assertEqual(v_rc, 0, f"verify failed: {v_out} {v_err}")
                report = json.loads(v_out)
                self.assertTrue(report["pass"])
                self.assertEqual(len(report["checks"]), 8)
                self.assertEqual(report["failedCount"], 0)

    def test_robot_provision_idempotency_preserves_keys_and_rotate_replaces(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root_dir = Path(tmp) / "sysroot"
            bundle1 = Path(tmp) / "b1.json"
            bundle2 = Path(tmp) / "b2.json"
            bundle3 = Path(tmp) / "b3.json"

            # First run (auto-generates UUID v4)
            rc1, out1, err1 = run_cli(
                [
                    "--mode",
                    "robot",
                    "--root",
                    str(root_dir),
                    "--board",
                    "rk3588",
                    "--ring",
                    "canary",
                    "--bundle-out",
                    str(bundle1),
                ]
            )
            self.assertEqual(rc1, 0, err1)
            s1 = json.loads(out1)

            dev_priv_before = (root_dir / "etc/doso/device-identity.key.pem").read_bytes()
            dev_pub_before = (root_dir / "etc/doso/device-identity.pub.pem").read_bytes()
            hlth_priv_before = (root_dir / "etc/doso/health-signing.key.pem").read_bytes()
            hlth_pub_before = (root_dir / "etc/doso/health-signing.pub.pem").read_bytes()

            # Second run without --device-id and without --rotate-keys -> preserves deviceId + BOTH keypairs
            rc2, out2, err2 = run_cli(
                [
                    "--mode",
                    "robot",
                    "--root",
                    str(root_dir),
                    "--board",
                    "rk3588",
                    "--ring",
                    "prod",
                    "--bundle-out",
                    str(bundle2),
                ]
            )
            self.assertEqual(rc2, 0, err2)
            s2 = json.loads(out2)
            self.assertEqual(s2["deviceId"], s1["deviceId"])
            self.assertEqual(s2["keyAction"]["deviceIdentity"], "preserved")
            self.assertEqual(s2["keyAction"]["healthSigning"], "preserved")
            self.assertEqual((root_dir / "etc/doso/device-identity.key.pem").read_bytes(), dev_priv_before)
            self.assertEqual((root_dir / "etc/doso/device-identity.pub.pem").read_bytes(), dev_pub_before)
            self.assertEqual((root_dir / "etc/doso/health-signing.key.pem").read_bytes(), hlth_priv_before)
            self.assertEqual((root_dir / "etc/doso/health-signing.pub.pem").read_bytes(), hlth_pub_before)

            # Third run WITH --rotate-keys -> rotates both keypairs cleanly and still passes verify
            rc3, out3, err3 = run_cli(
                [
                    "--mode",
                    "robot",
                    "--root",
                    str(root_dir),
                    "--board",
                    "rk3588",
                    "--rotate-keys",
                    "--bundle-out",
                    str(bundle3),
                ]
            )
            self.assertEqual(rc3, 0, err3)
            s3 = json.loads(out3)
            self.assertEqual(s3["keyAction"]["deviceIdentity"], "rotated")
            self.assertEqual(s3["keyAction"]["healthSigning"], "rotated")
            self.assertNotEqual((root_dir / "etc/doso/device-identity.key.pem").read_bytes(), dev_priv_before)
            self.assertNotEqual((root_dir / "etc/doso/health-signing.key.pem").read_bytes(), hlth_priv_before)

            v_rc, v_out, _ = run_cli(["--mode", "verify", "--root", str(root_dir)])
            self.assertEqual(v_rc, 0, v_out)
            self.assertTrue(json.loads(v_out)["pass"])

    def test_verify_fails_on_injected_vendor_key_and_non_loopback_bind(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root_dir = Path(tmp) / "sysroot"
            rc, _, err = run_cli(
                [
                    "--mode",
                    "robot",
                    "--root",
                    str(root_dir),
                    "--board",
                    "rdk-s100p",
                    "--device-id",
                    "22222222-3333-4444-8555-666666666666",
                ]
            )
            self.assertEqual(rc, 0, err)

            # Baseline passes
            v_rc, _, _ = run_cli(["--mode", "verify", "--root", str(root_dir)])
            self.assertEqual(v_rc, 0)

            # 1. Inject DASHSCOPE_API_KEY into voice.env -> FAIL
            voice_env = root_dir / "etc/doso/voice.env"
            orig_voice = voice_env.read_text(encoding="utf-8")
            voice_env.write_text(orig_voice + "DASHSCOPE_API_KEY=sk-test-leaked-key\n", encoding="utf-8")
            v_rc, v_out, _ = run_cli(["--mode", "verify", "--root", str(root_dir)])
            self.assertEqual(v_rc, 1)
            rep = json.loads(v_out)
            self.assertFalse(rep["pass"])
            failed_names = {c["name"] for c in rep["checks"] if not c["pass"]}
            self.assertIn("zero_vendor_keys", failed_names)

            # 2. Inject DOSO_VOICE_VERSION into voice.env -> FAIL (prevents release.json version freeze)
            voice_env.write_text(orig_voice + "DOSO_VOICE_VERSION=0.1.5\n", encoding="utf-8")
            v_rc, v_out, _ = run_cli(["--mode", "verify", "--root", str(root_dir)])
            self.assertEqual(v_rc, 1)
            failed_names = {c["name"] for c in json.loads(v_out)["checks"] if not c["pass"]}
            self.assertIn("zero_vendor_keys", failed_names)
            voice_env.write_text(orig_voice, encoding="utf-8")

            # 3. Change :5054 bind to 0.0.0.0:5054 -> FAIL
            bs_env = root_dir / "etc/doso/brainstem.env"
            orig_bs = bs_env.read_text(encoding="utf-8")
            bs_env.write_text(
                orig_bs.replace("DOSO_POLICY_ADMIN_LISTEN=127.0.0.1:5054", "DOSO_POLICY_ADMIN_LISTEN=0.0.0.0:5054"),
                encoding="utf-8",
            )
            v_rc, v_out, _ = run_cli(["--mode", "verify", "--root", str(root_dir)])
            self.assertEqual(v_rc, 1)
            failed_names = {c["name"] for c in json.loads(v_out)["checks"] if not c["pass"]}
            self.assertIn("policy_admin_loopback_bind", failed_names)
            bs_env.write_text(orig_bs, encoding="utf-8")

            # 4. Disable hardware safety gate in ota.env -> FAIL
            ota_env = root_dir / "etc/doso/ota.env"
            orig_ota = ota_env.read_text(encoding="utf-8")
            ota_env.write_text(
                orig_ota.replace("DOSO_OTA_REQUIRE_ALL_MOTORS_ONLINE=1", "DOSO_OTA_REQUIRE_ALL_MOTORS_ONLINE=0"),
                encoding="utf-8",
            )
            v_rc, v_out, _ = run_cli(["--mode", "verify", "--root", str(root_dir)])
            self.assertEqual(v_rc, 1)
            failed_names = {c["name"] for c in json.loads(v_out)["checks"] if not c["pass"]}
            self.assertIn("health_verify_key_wired", failed_names)
            ota_env.write_text(orig_ota, encoding="utf-8")

            # 5. Swap health-signing.pub.pem with device-identity.pub.pem -> FAIL key mismatch
            hlth_pub = root_dir / "etc/doso/health-signing.pub.pem"
            orig_hlth_pub = hlth_pub.read_bytes()
            hlth_pub.write_bytes((root_dir / "etc/doso/device-identity.pub.pem").read_bytes())
            v_rc, v_out, _ = run_cli(["--mode", "verify", "--root", str(root_dir)])
            self.assertEqual(v_rc, 1)
            failed_names = {c["name"] for c in json.loads(v_out)["checks"] if not c["pass"]}
            self.assertIn("health_signing_keypair", failed_names)
            hlth_pub.write_bytes(orig_hlth_pub)

            # Restored -> PASS again
            v_rc, _, _ = run_cli(["--mode", "verify", "--root", str(root_dir)])
            self.assertEqual(v_rc, 0)

    def test_verify_check_systemd_and_lf_watchdogs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root_dir = Path(tmp) / "sysroot"
            rc, _, err = run_cli(["--mode", "robot", "--root", str(root_dir), "--board", "rk3588"])
            self.assertEqual(rc, 0, err)

            # Missing systemd units -> FAIL when --check-systemd is set
            v_rc, v_out, _ = run_cli(["--mode", "verify", "--root", str(root_dir), "--check-systemd"])
            self.assertEqual(v_rc, 1)
            failed = {c["name"] for c in json.loads(v_out)["checks"] if not c["pass"]}
            self.assertIn("systemd_and_watchdogs", failed)

            # Populate required systemd units & pure-LF watchdogs -> PASS
            sd_dir = root_dir / "etc/systemd/system"
            sd_dir.mkdir(parents=True, exist_ok=True)
            (sd_dir / "doso-ota.service").write_text("[Unit]\nDescription=OTA\n", encoding="utf-8")
            (sd_dir / "doso-brainstem.service").write_text(
                "[Unit]\nOnFailure=doso-brainstem-watchdog.service\n", encoding="utf-8"
            )
            (sd_dir / "doso-brainstem-watchdog.service").write_text("[Unit]\n", encoding="utf-8")
            (sd_dir / "doso-voice.service").write_text("[Unit]\n", encoding="utf-8")
            bin_dir = root_dir / "opt/doso/bin"
            bin_dir.mkdir(parents=True, exist_ok=True)
            (bin_dir / "doso-brainstem-watchdog.sh").write_bytes(b"#!/usr/bin/env bash\nexit 0\n")
            (bin_dir / "doso-voice-watchdog.sh").write_bytes(b"#!/usr/bin/env bash\nexit 0\n")

            v_rc, v_out, _ = run_cli(["--mode", "verify", "--root", str(root_dir), "--check-systemd"])
            self.assertEqual(v_rc, 0, v_out)
            self.assertTrue(json.loads(v_out)["pass"])

            # CRLF in watchdog script -> FAIL
            (bin_dir / "doso-brainstem-watchdog.sh").write_bytes(b"#!/usr/bin/env bash\r\nexit 0\r\n")
            v_rc, v_out, _ = run_cli(["--mode", "verify", "--root", str(root_dir), "--check-systemd"])
            self.assertEqual(v_rc, 1)
            failed = {c["name"] for c in json.loads(v_out)["checks"] if not c["pass"]}
            self.assertIn("systemd_and_watchdogs", failed)

    def test_cloud_enroll_dry_run_and_live_mock_http_server(self) -> None:
        ota_token = "test-ota-bearer-secret-999"
        gw_token = "test-voice-admin-secret-888"
        state = MockCloudState()
        server = http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), make_mock_handler(state, ota_token, gw_token)
        )
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                root_dir = tmp_path / "sysroot"
                bundle_path = tmp_path / "bundle.json"
                sql_out = tmp_path / "enroll.sql"
                device_id = "33333333-4444-4555-8666-777777777777"

                # Step 1: Provision robot -> generate public bundle
                rc, _, err = run_cli(
                    [
                        "--mode",
                        "robot",
                        "--root",
                        str(root_dir),
                        "--board",
                        "rk3588",
                        "--device-id",
                        device_id,
                        "--label",
                        "thunder-rk3588-01",
                        "--ring",
                        "canary",
                        "--tenant-id",
                        "fudan_expo",
                        "--bundle-out",
                        str(bundle_path),
                    ]
                )
                self.assertEqual(rc, 0, err)

                # Step 2: cloud-enroll --dry-run (zero HTTP requests, zero tokens needed)
                dr_rc, dr_out, dr_err = run_cli(
                    [
                        "--mode",
                        "cloud-enroll",
                        "--bundle",
                        str(bundle_path),
                        "--ota-url",
                        f"http://127.0.0.1:{port}/ota",
                        "--voice-gateway-url",
                        f"http://127.0.0.1:{port}/voice",
                        "--dry-run",
                    ]
                )
                self.assertEqual(dr_rc, 0, dr_err)
                dr_rep = json.loads(dr_out)
                self.assertTrue(dr_rep["ok"])
                self.assertTrue(dr_rep["dryRun"])
                self.assertEqual(dr_rep["otaRelease"]["status"], "dry_run")
                self.assertEqual(dr_rep["voiceGateway"]["status"], "dry_run")
                self.assertEqual(
                    dr_rep["voiceGateway"]["url"],
                    f"http://127.0.0.1:{port}/voice/admin/v1/devices/{device_id}/tenant",
                )
                self.assertEqual(len(state.requests), 0)

                # Step 3: Live cloud-enroll against mock server (OTA + Voice Identity API + Voice Gateway)
                live_rc, live_out, live_err = run_cli(
                    [
                        "--mode",
                        "cloud-enroll",
                        "--bundle",
                        str(bundle_path),
                        "--ota-url",
                        f"http://127.0.0.1:{port}/ota",
                        "--voice-gateway-url",
                        f"http://127.0.0.1:{port}/voice",
                        "--voice-identity-api-url",
                        f"http://127.0.0.1:{port}/rpc/enroll-voice-identity",
                        "--sql-out",
                        str(sql_out),
                    ],
                    env_overrides={
                        "DOSO_RELEASE_API_TOKEN": ota_token,
                        "DOSO_VOICE_ADMIN_TOKEN": gw_token,
                    },
                )
                self.assertEqual(live_rc, 0, live_err)
                # Secrets must never appear in stdout or stderr
                self.assertNotIn(ota_token, live_out)
                self.assertNotIn(gw_token, live_out)
                self.assertNotIn(ota_token, live_err)
                self.assertNotIn(gw_token, live_err)

                live_rep = json.loads(live_out)
                self.assertTrue(live_rep["ok"])
                self.assertFalse(live_rep["dryRun"])
                self.assertEqual(live_rep["otaRelease"]["status"], "enrolled")
                self.assertEqual(live_rep["otaRelease"]["httpStatus"], 200)
                self.assertEqual(live_rep["voiceGateway"]["status"], "enrolled")
                self.assertEqual(live_rep["voiceGateway"]["response"]["etag"], '"mock-etag-001"')
                self.assertEqual(live_rep["voiceIdentity"]["status"], "enrolled_via_api")

                # Verify exact HTTP calls recorded by mock server
                self.assertEqual(len(state.requests), 3)
                ota_req = state.requests[0]
                self.assertEqual(ota_req["method"], "PUT")
                self.assertEqual(ota_req["path"], f"/ota/v1/devices/{device_id}")
                self.assertEqual(ota_req["body"]["hardwareRevision"], "rk3588")
                self.assertEqual(ota_req["body"]["ring"], "canary")
                self.assertTrue(ota_req["body"]["enabled"])

                id_req = state.requests[1]
                self.assertEqual(id_req["method"], "POST")
                self.assertEqual(id_req["path"], "/rpc/enroll-voice-identity")
                self.assertEqual(id_req["body"]["device_id"], device_id)
                self.assertIn("-----BEGIN PUBLIC KEY-----", id_req["body"]["public_key_pem"])

                gw_req = state.requests[2]
                self.assertEqual(gw_req["method"], "PUT")
                self.assertEqual(gw_req["path"], f"/voice/admin/v1/devices/{device_id}/tenant")
                self.assertEqual(gw_req["body"], {"tenant_id": "fudan_expo"})

                # Verify SQL file content & pure LF
                sql_bytes = sql_out.read_bytes()
                self.assertNotIn(b"\r", sql_bytes)
                sql_text = sql_bytes.decode("utf-8")
                self.assertIn("INSERT INTO private.voice_device_identities", sql_text)
                self.assertIn("ON CONFLICT (device_id) DO UPDATE SET", sql_text)
                self.assertIn(device_id, sql_text)

                # Step 4: Refuse bundle containing PRIVATE KEY material
                tainted_bundle = tmp_path / "tainted.json"
                tainted_bundle.write_text(
                    bundle_path.read_text(encoding="utf-8") + "\n-----BEGIN PRIVATE KEY-----\n",
                    encoding="utf-8",
                )
                bad_rc, _, bad_err = run_cli(
                    [
                        "--mode",
                        "cloud-enroll",
                        "--bundle",
                        str(tainted_bundle),
                        "--dry-run",
                    ]
                )
                self.assertEqual(bad_rc, 2)
                self.assertIn("PRIVATE KEY", bad_err)
        finally:
            server.shutdown()
            server.server_close()

    def test_ota_verify_key_src_and_voice_gateway_url_normalization(self) -> None:
        self.assertEqual(
            PROVISION.build_voice_gateway_tenant_url("https://api.dosorobotics.com/voice", "dev-1"),
            "https://api.dosorobotics.com/voice/admin/v1/devices/dev-1/tenant",
        )
        self.assertEqual(
            PROVISION.build_voice_gateway_tenant_url("https://api.dosorobotics.com", "dev-1"),
            "https://api.dosorobotics.com/voice/admin/v1/devices/dev-1/tenant",
        )
        self.assertEqual(
            PROVISION.build_voice_gateway_tenant_url("http://127.0.0.1:8150/", "dev-1"),
            "http://127.0.0.1:8150/voice/admin/v1/devices/dev-1/tenant",
        )

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            priv_src = tmp_path / "release-signing.key.pem"
            pub_src = tmp_path / "release-signing.pub.pem"
            PROVISION.ensure_ed25519_keypair(priv_src, pub_src)

            root_ok = tmp_path / "root-ok"
            rc, _, err = run_cli(
                [
                    "--mode",
                    "robot",
                    "--root",
                    str(root_ok),
                    "--board",
                    "rdk-s100p",
                    "--ota-verify-key-src",
                    str(pub_src),
                ]
            )
            self.assertEqual(rc, 0, err)
            self.assertEqual(
                (root_ok / "etc/doso/ota-release-signing.pub.pem").read_bytes(),
                pub_src.read_bytes(),
            )
            v_rc, v_out, _ = run_cli(["--mode", "verify", "--root", str(root_ok)])
            self.assertEqual(v_rc, 0, v_out)

            # Passing a private key as --ota-verify-key-src must be rejected
            root_bad = tmp_path / "root-bad"
            bad_rc, _, bad_err = run_cli(
                [
                    "--mode",
                    "robot",
                    "--root",
                    str(root_bad),
                    "--board",
                    "rdk-s100p",
                    "--ota-verify-key-src",
                    str(priv_src),
                ]
            )
            self.assertEqual(bad_rc, 2)
            self.assertIn("PRIVATE KEY", bad_err)


if __name__ == "__main__":
    unittest.main()
