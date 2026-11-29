#!/usr/bin/env python3
"""Unit and integration tests for tools/ota-console/server.py."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import tempfile
import threading
import unittest
import urllib.error
import urllib.parse
import urllib.request
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from unittest import mock

CONSOLE_SERVER_PATH = Path(__file__).resolve().parent / "server.py"
SPEC = importlib.util.spec_from_file_location("doso_ota_console_server", CONSOLE_SERVER_PATH)
assert SPEC and SPEC.loader
console = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(console)


class MockCloudState:
    def __init__(self, expected_token: str = "secret-bearer-token-123456") -> None:
        self.expected_token = expected_token
        self.releases: dict[str, dict[str, Any]] = {}
        self.registered_devices: dict[str, dict[str, Any]] = {
            "dog-01": {
                "deviceId": "dog-01",
                "model": "THUNDER 01",
                "hardwareRevision": "rdk-s100p",
                "enabled": True,
                "ring": "canary",
                "tags": ["dog1"],
            }
        }
        self.devices: list[dict[str, Any]] = [
            {
                "deviceId": "dog-01",
                "reportedAtMs": 1764200000000,
                "lastSeenAgeMs": 5000,
                "firmwareVersion": "0.1.0",
                "releaseId": "brainstem-0.1.0",
                "brainstemReady": True,
                "strategyReady": True,
                "canReadOnly": False,
                "activeProfile": "walk",
                "slots": {"locomotion": "policy-0.1.0"},
                "policies": [],
            }
        ]
        self.jobs: dict[str, dict[str, Any]] = {}
        self.commands: dict[str, dict[str, Any]] = {}
        self.rollouts: dict[str, dict[str, Any]] = {}
        self.android: dict[str, dict[str, Any]] = {}


def start_mock_cloud(state: MockCloudState) -> tuple[ThreadingHTTPServer, str]:
    class CloudHandler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:
            return

        def _send(self, code: int, obj: Any) -> None:
            raw = json.dumps(obj).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def _check_auth(self) -> bool:
            if self.headers.get("Authorization") != f"Bearer {state.expected_token}":
                self._send(401, {"error": "unauthorized"})
                return False
            return True

        def _read_json(self) -> dict[str, Any]:
            n = int(self.headers.get("Content-Length", "0"))
            return json.loads(self.rfile.read(n).decode("utf-8")) if n else {}

        def do_GET(self) -> None:
            parsed = urllib.parse.urlparse(self.path)
            path = parsed.path
            if path == "/health":
                self._send(200, {"service": "doso-ota-release", "version": "0.1.0", "ready": True})
                return
            if path == "/v1/apps/android/latest":
                qs = urllib.parse.parse_qs(parsed.query)
                ch = qs.get("channel", ["prod"])[0]
                vc = int(qs.get("version_code", ["0"])[0])
                rel = state.android.get(ch)
                if not rel:
                    self._send(404, {"error": "app_release_not_found"})
                    return
                update_avail = rel["versionCode"] > vc
                self._send(
                    200,
                    {
                        **rel,
                        "updateAvailable": update_avail,
                        "forceUpdate": update_avail and rel.get("mandatory", False),
                        "downloadUrl": f"https://oss.example/{rel['objectKey']}?sig=ok",
                    },
                )
                return

            if not self._check_auth():
                return
            if path == "/v1/devices":
                self._send(200, list(state.registered_devices.values()))
                return
            if path == "/v1/devices/status":
                self._send(200, state.devices)
                return
            if path == "/v1/releases":
                self._send(200, list(state.releases.values()))
                return
            if path == "/v1/rollouts":
                self._send(200, list(state.rollouts.values()))
                return
            if path == "/v1/jobs":
                self._send(200, list(state.jobs.values()))
                return
            if path.startswith("/v1/devices/") and path.endswith("/commands"):
                dev_id = path.split("/")[3]
                items = [c for c in state.commands.values() if c["deviceId"] == dev_id]
                self._send(200, items)
                return
            if path.startswith("/v1/devices/") and path.endswith("/firmware/releases"):
                self._send(200, list(state.releases.values()))
                return
            if "/firmware/jobs/" in path:
                job_id = path.rsplit("/", 1)[-1]
                job = state.jobs.get(job_id)
                if not job:
                    self._send(404, {"error": "job_not_found"})
                    return
                self._send(200, job)
                return
            self._send(404, {"error": "not_found"})

        def do_PUT(self) -> None:
            if not self._check_auth():
                return
            parsed = urllib.parse.urlparse(self.path)
            path = parsed.path
            body = self._read_json()
            if path.startswith("/v1/devices/"):
                dev_id = urllib.parse.unquote(path.split("/", 3)[3])
                rec = {"deviceId": dev_id, **body}
                state.registered_devices[dev_id] = rec
                self._send(200, rec)
                return
            self._send(404, {"error": "not_found"})

        def do_DELETE(self) -> None:
            if not self._check_auth():
                return
            parsed = urllib.parse.urlparse(self.path)
            path = parsed.path
            if path.startswith("/v1/devices/"):
                dev_id = urllib.parse.unquote(path.split("/", 3)[3])
                state.registered_devices.pop(dev_id, None)
                self._send(200, {"deleted": True, "deviceId": dev_id})
                return
            self._send(404, {"error": "not_found"})

        def do_POST(self) -> None:
            if not self._check_auth():
                return
            parsed = urllib.parse.urlparse(self.path)
            path = parsed.path
            body = self._read_json()

            if path == "/v1/releases/bundle":
                summary = {
                    "releaseId": body["releaseId"],
                    "version": body["version"],
                    "sequence": body["sequence"],
                    "channel": body["channel"],
                    "model": "THUNDER 01",
                    "hardwareRevision": "rdk-s100p",
                    "artifactSizeBytes": 0,
                    "artifactSha256": "",
                    "artifactType": "release_bundle",
                    "sourceReleaseIds": body.get("sourceReleaseIds", []),
                    **({"minAppVersion": body["minAppVersion"]} if body.get("minAppVersion") else {}),
                    **({"requires": body["requires"]} if body.get("requires") else {}),
                    **({"changelog": body["changelog"]} if body.get("changelog") else {}),
                }
                state.releases[body["releaseId"]] = summary
                self._send(201, summary)
                return

            if path == "/v1/releases":
                m = body["manifest"]
                summary = {
                    "releaseId": m["releaseId"],
                    "version": m["version"],
                    "sequence": m["sequence"],
                    "channel": m["channel"],
                    "model": m["model"],
                    "hardwareRevision": m["hardwareRevision"],
                    "artifactSizeBytes": m["artifactSizeBytes"],
                    "artifactSha256": m["artifactSha256"],
                    "artifactType": m["artifactType"],
                    **({"minAppVersion": m["minAppVersion"]} if m.get("minAppVersion") else {}),
                    **({"requires": m["requires"]} if m.get("requires") else {}),
                }
                state.releases[m["releaseId"]] = summary
                self._send(201, summary)
                return

            if path == "/v1/apps/android/releases":
                rel = {**body, "publishedAtMs": 1764200100000}
                state.android[body["channel"]] = rel
                self._send(200, rel)
                return

            if path.startswith("/v1/devices/") and path.endswith("/commands"):
                dev_id = path.split("/")[3]
                cid = f"cmd-{len(state.commands) + 1}"
                cmd = {
                    "commandId": cid,
                    "deviceId": dev_id,
                    "kind": body["kind"],
                    "unit": body.get("unit"),
                    "status": "pending",
                    "createdAtMs": 1764200300000,
                    "updatedAtMs": 1764200300000,
                    "expiresAtMs": 1764200900000,
                }
                state.commands[cid] = cmd
                self._send(202, cmd)
                return

            if "/commands/" in path and path.endswith("/cancel"):
                cid = path.split("/")[-2]
                cmd = state.commands[cid]
                cmd["status"] = "cancelled"
                self._send(200, cmd)
                return

            if path.startswith("/v1/devices/") and path.endswith("/firmware/jobs"):
                dev_id = path.split("/")[3]
                job_id = f"job-{len(state.jobs) + 1}"
                job = {
                    "jobId": job_id,
                    "deviceId": dev_id,
                    "releaseId": body["releaseId"],
                    "idempotencyKey": body["idempotencyKey"],
                    "phase": "scheduled",
                    "bytesDownloaded": 0,
                }
                state.jobs[job_id] = job
                self._send(202, job)
                return

            if "/firmware/jobs/" in path and path.endswith("/cancel"):
                job_id = path.split("/")[-2]
                job = state.jobs[job_id]
                job["phase"] = "cancelled"
                self._send(200, job)
                return

            if path == "/v1/rollouts":
                rid = body.get("rolloutId") or f"ro-{len(state.rollouts) + 1}"
                ro = {
                    "rolloutId": rid,
                    "releaseId": body["releaseId"],
                    "targetModel": body.get("targetModel", "THUNDER 01"),
                    "status": "active",
                    "currentStageIndex": 0,
                    "createdAtMs": 1764200200000,
                    "stageCounts": [
                        {
                            "stageIndex": idx,
                            "name": st["name"],
                            "ring": st["ring"],
                            "percent": st["percent"],
                            "total": 0,
                            "inProgress": 0,
                            "waitingSafeWindow": 0,
                            "succeeded": 0,
                            "failed": 0,
                            "rolledBack": 0,
                            "recoveryRequired": 0,
                        }
                        for idx, st in enumerate(body["stages"])
                    ],
                }
                state.rollouts[rid] = ro
                self._send(201, ro)
                return

            if path.startswith("/v1/rollouts/"):
                parts = path.split("/")
                rid, act = parts[3], parts[4]
                ro = state.rollouts[rid]
                if act == "promote":
                    ro["currentStageIndex"] += 1
                elif act == "pause":
                    ro["status"] = "paused_manual"
                elif act == "resume":
                    ro["status"] = "active"
                elif act == "abort":
                    ro["status"] = "aborted"
                self._send(200, ro)
                return

            self._send(404, {"error": "not_found"})

    srv = ThreadingHTTPServer(("127.0.0.1", 0), CloudHandler)
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, f"http://127.0.0.1:{srv.server_address[1]}"


class OtaConsoleTests(unittest.TestCase):
    def setUp(self) -> None:
        os.environ["DOSO_OTA_CONSOLE_QUIET"] = "1"
        os.environ["DOSO_OTA_CONSOLE_DISABLE_SWAS"] = "1"
        self.tmp = tempfile.TemporaryDirectory()
        self.tmp_path = Path(self.tmp.name)
        self.cfg_path = self.tmp_path / "console.env"

        self.cloud_state = MockCloudState()
        self.cloud_srv, self.cloud_url = start_mock_cloud(self.cloud_state)

        self.console_srv = console.create_server("127.0.0.1", 0, config_path=self.cfg_path)
        self.console_thread = threading.Thread(target=self.console_srv.serve_forever, daemon=True)
        self.console_thread.start()
        self.base_url = f"http://127.0.0.1:{self.console_srv.server_address[1]}"

    def tearDown(self) -> None:
        self.console_srv.shutdown()
        self.console_srv.server_close()
        self.cloud_srv.shutdown()
        self.cloud_srv.server_close()
        self.tmp.cleanup()

    def _req(
        self,
        method: str,
        path: str,
        body: Any = None,
        headers: dict[str, str] | None = None,
        raw_bytes: bytes | None = None,
    ) -> tuple[int, Any]:
        hdrs = {"X-DOSO-Console": "1"}
        if headers:
            hdrs.update(headers)
        data = raw_bytes
        if body is not None:
            hdrs["Content-Type"] = "application/json"
            data = json.dumps(body).encode("utf-8")
        req = urllib.request.Request(self.base_url + path, data=data, headers=hdrs, method=method)
        try:
            with urllib.request.urlopen(req, timeout=10) as resp:
                raw = resp.read()
                ctype = resp.headers.get("Content-Type", "")
                if "application/json" in ctype:
                    return resp.status, json.loads(raw.decode("utf-8"))
                return resp.status, raw
        except urllib.error.HTTPError as err:
            raw = err.read()
            return err.code, json.loads(raw.decode("utf-8"))

    def _configure_console(self) -> None:
        status, cfg = self._req(
            "POST",
            "/api/config",
            body={
                "cloudUrl": self.cloud_url,
                "apiToken": self.cloud_state.expected_token,
                "ossBucket": "test-bucket",
                "ossEndpoint": "oss-cn-shanghai.aliyuncs.com",
                "ossAccessKeyId": "LTAI5tTestAccessKeyId",
                "ossAccessKeySecret": "SuperSecretOssKey987654321",
            },
        )
        self.assertEqual(status, HTTPStatus.OK)
        self.assertTrue(cfg["tokenConfigured"])
        self.assertTrue(cfg["ossConfigured"])
        # Secrets must NEVER be echoed back in full
        cfg_dump = json.dumps(cfg)
        self.assertNotIn(self.cloud_state.expected_token, cfg_dump)
        self.assertNotIn("SuperSecretOssKey987654321", cfg_dump)

    def test_static_pages_and_security_guards(self) -> None:
        st, html = self._req("GET", "/")
        self.assertEqual(st, 200)
        self.assertIn(b"DOSO OTA", html)

        # Missing X-DOSO-Console header rejected on POST
        req = urllib.request.Request(
            self.base_url + "/api/config",
            data=b"{}",
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with self.assertRaises(urllib.error.HTTPError) as ctx:
            urllib.request.urlopen(req, timeout=5)
        self.assertEqual(ctx.exception.code, 403)

        # Cross-origin POST rejected
        st_origin, err = self._req(
            "POST",
            "/api/config",
            body={"cloudUrl": self.cloud_url},
            headers={"Origin": "https://evil.example"},
        )
        self.assertEqual(st_origin, 403)
        self.assertEqual(err["error"], "forbidden_origin")

    def test_config_preserves_existing_secrets(self) -> None:
        self._configure_console()
        st, cfg = self._req("POST", "/api/config", body={"defaultModel": "THUNDER 02"})
        self.assertEqual(st, 200)
        self.assertEqual(cfg["defaultModel"], "THUNDER 02")
        self.assertTrue(cfg["tokenConfigured"])
        self.assertTrue(cfg["ossConfigured"])

        st_h, health = self._req("GET", "/api/health")
        self.assertEqual(st_h, 200)
        self.assertTrue(health["cloudReachable"])
        self.assertTrue(health["authOk"])
        self.assertTrue(health["releasesApiReady"])

    def test_robot_publish_dispatch_and_rollout_lifecycle(self) -> None:
        self._configure_console()

        # Build a valid brainstem source directory
        src_dir = self.tmp_path / "pkg_brainstem"
        (src_dir / "bin").mkdir(parents=True)
        (src_dir / "bin" / "doso-brainstem").write_bytes(b"\x7fELF-mock-brainstem-binary")
        (src_dir / "data" / "gestures").mkdir(parents=True)
        (src_dir / "data" / "gestures" / "library.json").write_text('{"gestures":[]}', encoding="utf-8")

        st_ins, info = self._req("POST", "/api/inspect-path", body={"path": str(src_dir)})
        self.assertEqual(st_ins, 200)
        self.assertTrue(info["hasBrainstemBin"])
        self.assertEqual(info["guessedArtifactType"], "brainstem_release")

        uploaded_keys: list[str] = []

        def fake_oss_upload(**kwargs: Any) -> dict[str, Any]:
            uploaded_keys.append(kwargs["object_key"])
            sha, size = console.ops.sha256_file(kwargs["file_path"])
            return {
                "uploaded": True,
                "url": f"https://mock-oss/{kwargs['object_key']}",
                "objectKey": kwargs["object_key"],
                "sizeBytes": size,
                "sha256": sha,
            }

        with mock.patch.object(console.ops, "upload_to_oss", side_effect=fake_oss_upload):
            st_pub, res = self._req(
                "POST",
                "/api/releases/publish",
                body={
                    "artifactType": "brainstem_release",
                    "channel": "qa",
                    "version": "0.2.0",
                    "sequence": 10,
                    "releaseId": "brainstem-0.2.0-qa-s10",
                    "sourceMode": "local_dir",
                    "localPath": str(src_dir),
                    "dispatchMode": "device",
                    "deviceId": "dog-01",
                },
            )

        self.assertEqual(st_pub, 200)
        self.assertEqual(res["releaseId"], "brainstem-0.2.0-qa-s10")
        self.assertEqual(uploaded_keys, ["firmware/qa/brainstem-0.2.0-qa-s10/brainstem.tar.gz"])
        self.assertEqual(res["job"]["deviceId"], "dog-01")
        self.assertEqual(res["job"]["phase"], "scheduled")

        # Remote command enqueue, list, and cancel via console proxy
        st_cmd, cmd_rec = self._req(
            "POST",
            "/api/devices/dog-01/commands",
            body={"kind": "ops_tunnel_ensure"},
        )
        self.assertEqual(st_cmd, 202)
        self.assertEqual(cmd_rec["kind"], "ops_tunnel_ensure")
        st_cl, cmd_list = self._req("GET", "/api/devices/dog-01/commands")
        self.assertEqual(st_cl, 200)
        self.assertEqual(len(cmd_list), 1)
        st_cc, cmd_can = self._req("POST", f"/api/devices/dog-01/commands/{cmd_rec['commandId']}/cancel", body={})
        self.assertEqual(st_cc, 200)
        self.assertEqual(cmd_can["status"], "cancelled")

        # Cancel the job
        job_id = res["job"]["jobId"]
        st_can, can = self._req("POST", f"/api/jobs/dog-01/{job_id}/cancel", body={})
        self.assertEqual(st_can, 200)
        self.assertEqual(can["phase"], "cancelled")

        # Create & promote/pause/resume/abort a rollout
        st_ro, ro = self._req(
            "POST",
            "/api/rollouts",
            body={"releaseId": "brainstem-0.2.0-qa-s10", "rolloutId": "ro-020", "preset": "standard"},
        )
        self.assertEqual(st_ro, 201)
        self.assertEqual(ro["status"], "active")
        self.assertEqual(len(ro["stageCounts"]), 3)

        st_p, ro_p = self._req("POST", "/api/rollouts/ro-020/promote", body={})
        self.assertEqual(st_p, 200)
        self.assertEqual(ro_p["currentStageIndex"], 1)

        st_pause, ro_pause = self._req("POST", "/api/rollouts/ro-020/pause", body={})
        self.assertEqual(st_pause, 200)
        self.assertEqual(ro_pause["status"], "paused_manual")

        st_res, ro_res = self._req("POST", "/api/rollouts/ro-020/resume", body={})
        self.assertEqual(st_res, 200)
        self.assertEqual(ro_res["status"], "active")

        st_ab, ro_ab = self._req("POST", "/api/rollouts/ro-020/abort", body={})
        self.assertEqual(st_ab, 200)
        self.assertEqual(ro_ab["status"], "aborted")

        # Overview aggregates everything cleanly
        st_ov, ov = self._req("GET", "/api/overview")
        self.assertEqual(st_ov, 200)
        self.assertEqual(len(ov["devices"]), 1)
        self.assertEqual(len(ov["releases"]), 1)
        self.assertEqual(len(ov["rollouts"]), 1)
        self.assertEqual(ov["trackedJobs"][0]["phase"], "cancelled")

    def test_upload_raw_brainstem_binary_dry_run_and_android_publish(self) -> None:
        self._configure_console()

        # Upload raw doso-brainstem binary -> auto-packages in dry-run
        bin_bytes = b"\x7fELF-direct-upload-brainstem"
        st_up, up = self._req(
            "POST",
            "/api/uploads",
            raw_bytes=bin_bytes,
            headers={"X-Upload-Filename": "doso-brainstem"},
        )
        self.assertEqual(st_up, 201)
        self.assertEqual(up["sha256"], hashlib.sha256(bin_bytes).hexdigest())

        st_dry, dry = self._req(
            "POST",
            "/api/releases/publish",
            body={
                "artifactType": "brainstem_release",
                "channel": "qa",
                "version": "0.2.1",
                "sequence": 11,
                "releaseId": "brainstem-0.2.1-qa-s11",
                "sourceMode": "upload",
                "uploadId": up["uploadId"],
                "dryRun": True,
            },
        )
        self.assertEqual(st_dry, 200)
        self.assertTrue(dry["dryRun"])
        self.assertEqual(dry["package"]["artifactType"], "brainstem_release")

        # Upload APK & publish end-to-end
        apk_bytes = b"PK\x03\x04mock-apk-payload-for-doso"
        st_apk_up, apk_up = self._req(
            "POST",
            "/api/uploads",
            raw_bytes=apk_bytes,
            headers={"X-Upload-Filename": "app-qa.apk"},
        )
        self.assertEqual(st_apk_up, 201)

        def fake_apk_oss(**kwargs: Any) -> dict[str, Any]:
            sha, size = console.ops.sha256_file(kwargs["file_path"])
            return {"uploaded": True, "objectKey": kwargs["object_key"], "sizeBytes": size, "sha256": sha}

        with mock.patch.object(console.ops, "upload_to_oss", side_effect=fake_apk_oss):
            st_pub, res = self._req(
                "POST",
                "/api/android/publish",
                body={
                    "sourceMode": "upload",
                    "uploadId": apk_up["uploadId"],
                    "channel": "qa",
                    "versionName": "0.1.0",
                    "versionCode": 57,
                    "changelog": "降载流畅版",
                },
            )
        self.assertEqual(st_pub, 200)
        self.assertTrue(res["verifiedLatest"]["updateAvailable"])
        self.assertEqual(res["verifiedLatest"]["versionCode"], 57)

        st_ov, ov = self._req("GET", "/api/overview")
        self.assertEqual(st_ov, 200)
        self.assertEqual(ov["android"]["qa"]["versionCode"], 57)

    def test_device_crud_bundle_and_robot_ops_guardrails(self) -> None:
        self._configure_console()

        # Device auto-UUID registration & deletion
        st_up, saved = self._req(
            "POST",
            "/api/devices/upsert",
            body={"model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "ring": "prod", "tags": "batch1, dog9"},
        )
        self.assertEqual(st_up, 200)
        self.assertEqual(saved["ring"], "prod")
        self.assertEqual(saved["tags"], ["batch1", "dog9"])
        new_id = saved["deviceId"]
        self.assertGreaterEqual(len(new_id), 32)

        st_del, deleted = self._req("POST", f"/api/devices/{new_id}/delete", body={})
        self.assertEqual(st_del, 200)
        self.assertTrue(deleted["deleted"])

        # Release bundle composition
        st_b, bundle = self._req(
            "POST",
            "/api/releases/bundle",
            body={
                "releaseId": "bundle-1.0.0-stable",
                "version": "1.0.0",
                "sequence": 50,
                "channel": "stable",
                "sourceReleaseIds": ["rel-1"],
            },
        )
        self.assertEqual(st_b, 201)
        self.assertEqual(bundle["artifactType"], "release_bundle")

        # Robot ops safety guardrails
        st_bad_svc, err_svc = self._req(
            "POST",
            "/api/ops/service",
            body={"target": {"mode": "tunnel", "port": 22003}, "unit": "sshd.service", "action": "stop"},
        )
        self.assertEqual(st_bad_svc, 400)
        self.assertIn("白名单", err_svc["error"])

        st_bad_del, err_del = self._req(
            "POST",
            "/api/ops/files/delete",
            body={"target": {"mode": "tunnel", "port": 22003}, "path": "/etc/doso"},
        )
        self.assertEqual(st_bad_del, 400)
        self.assertIn("禁止删除", err_del["error"])

        # Mocked ops status & file listing
        with mock.patch.object(
            console.robot_ops,
            "list_dir",
            return_value={"path": "/opt/doso", "parent": "/opt", "entries": [{"name": "data", "path": "/opt/doso/data", "isDir": True, "sizeBytes": 0, "mode": "755", "modifiedAtMs": 0}]},
        ):
            st_ls, ls = self._req(
                "POST",
                "/api/ops/files/list",
                body={"target": {"mode": "tunnel", "port": 22003}, "path": "/opt/doso"},
            )
            self.assertEqual(st_ls, 200)
            self.assertEqual(ls["entries"][0]["name"], "data")

    def test_provision_helpers_and_endpoints(self) -> None:
        self._configure_console()

        # Pure helper validation
        self.assertTrue(console.provision_ops.is_valid_uuid_v4("13131313-1313-4131-8131-131313131313"))
        self.assertFalse(console.provision_ops.is_valid_uuid_v4("JETSON-NX-191-UNPROVISIONED"))
        self.assertEqual(
            console.provision_ops.infer_hardware_revision("NVIDIA Jetson Xavier NX Developer Kit"),
            "jetson-xavier-nx",
        )

        # ECS issue script & bundle parser round-trip
        dev_uuid = "44444444-4444-4444-8444-444444444444"
        script = console.provision_ops.build_ecs_issue_script(
            dev_uuid,
            "-----BEGIN CERTIFICATE REQUEST-----\nAAA\n-----END CERTIFICATE REQUEST-----\n",
            "-----BEGIN PUBLIC KEY-----\nBBB\n-----END PUBLIC KEY-----\n",
        )
        self.assertIn(dev_uuid, script)
        self.assertIn("mosquitto --test-config", script)

        sample_out = (
            f"noise\n{console.provision_ops.ECS_BUNDLE_BEGIN}\n"
            + json.dumps(
                {
                    "deviceId": dev_uuid,
                    "deviceCrt": "-----BEGIN CERTIFICATE-----\nCERT\n-----END CERTIFICATE-----",
                    "caCrt": "-----BEGIN CERTIFICATE-----\nCA\n-----END CERTIFICATE-----",
                    "gatewaySigningPub": "-----BEGIN PUBLIC KEY-----\nGW\n-----END PUBLIC KEY-----",
                }
            )
            + f"\n{console.provision_ops.ECS_BUNDLE_END}\n"
        )
        parsed = console.provision_ops.parse_ecs_bundle_output(sample_out)
        self.assertEqual(parsed["deviceId"], dev_uuid)
        self.assertIn("BEGIN CERTIFICATE", parsed["deviceCrt"])
        self.assertIn("BEGIN PUBLIC KEY", parsed["gatewaySigningPub"])

        # Zero-manual provisioning helpers: ELF validation, OTA bind compatibility,
        # brainstem.env sanitization (preserving CAN), agent.env reconciliation, existing-slot retention
        fake_aarch64_elf = b"\x7fELF" + b"\x00" * 14 + (183).to_bytes(2, "little") + b"\x00" * 16
        fake_x86_elf = b"\x7fELF" + b"\x00" * 14 + (62).to_bytes(2, "little") + b"\x00" * 16
        console.provision_ops.validate_arm64_elf(fake_aarch64_elf, "doso-ota")
        with self.assertRaises(console.provision_ops.ProvisionError):
            console.provision_ops.validate_arm64_elf(fake_x86_elf, "doso-ota")
        with self.assertRaises(console.provision_ops.ProvisionError):
            console.provision_ops.validate_arm64_elf(b"not-an-elf", "doso-cloud-link")

        env_legacy = console.provision_ops.render_ota_env(
            device_id=dev_uuid,
            model="THUNDER 01",
            hardware_revision="jetson-xavier-nx",
            brainstem_version="0.0.6-qa.2",
            cloud_url="https://api.dosorobotics.com/ota",
            cloud_token="tok",
            supports_lan_signed_only=False,
        )
        self.assertIn("DOSO_OTA_BIND=127.0.0.1:13147", env_legacy)
        self.assertNotIn("DOSO_OTA_LAN_SIGNED_ONLY=1", env_legacy)

        env_modern = console.provision_ops.render_ota_env(
            device_id=dev_uuid,
            model="THUNDER 01",
            hardware_revision="rdk-s100p",
            brainstem_version="0.0.6-qa.2",
            cloud_url="https://api.dosorobotics.com/ota",
            cloud_token="tok",
            supports_lan_signed_only=True,
        )
        self.assertIn("DOSO_OTA_BIND=0.0.0.0:13147", env_modern)
        self.assertIn("DOSO_OTA_LAN_SIGNED_ONLY=1", env_modern)

        cleaned_bs, removed_keys = console.provision_ops.sanitize_brainstem_env(
            "DOSO_HARDWARE_CONFIG=/etc/doso/thunder_v4.yaml\n"
            "DOSO_CAN_IFACES=can0,can1,can2,can3\n"
            "DOSO_FIRMWARE_VERSION=0.0.5\n"
            "DOSO_RELEASE_ID=old-rel\n"
            "DOSO_GESTURES_DIR=/opt/doso/old/gestures\n"
        )
        self.assertEqual(removed_keys, ["DOSO_FIRMWARE_VERSION", "DOSO_RELEASE_ID", "DOSO_GESTURES_DIR"])
        self.assertIn("DOSO_CAN_IFACES=can0,can1,can2,can3", cleaned_bs)
        self.assertIn("DOSO_HARDWARE_CONFIG=/etc/doso/thunder_v4.yaml", cleaned_bs)
        self.assertIn("# [provision-cleared] DOSO_FIRMWARE_VERSION=0.0.5", cleaned_bs)

        reconciled = console.provision_ops.reconcile_agent_env(
            "DOSO_CLOUD_ON=false\nDOSO_DEVICE_ID=OLD-UNPROVISIONED\nDOSO_GNSS_STATUS=/dev/shm/gnss.json\n",
            device_id=dev_uuid,
            cloud_on=True,
        )
        self.assertIn(f"DOSO_DEVICE_ID={dev_uuid}", reconciled)
        self.assertIn("DOSO_CLOUD_ON=true", reconciled)
        self.assertIn("DOSO_MQTT_URL=mqtts://8.153.169.177:8883", reconciled)
        self.assertIn("DOSO_GATEWAY_PUBLIC_KEY=/etc/doso/robot-cloud/agent/gateway-signing.pub", reconciled)
        self.assertIn("DOSO_GNSS_STATUS=/dev/shm/gnss.json", reconciled)

        retained = console.provision_ops.resolve_existing_device_slot(
            dev_uuid,
            [
                {
                    "deviceId": dev_uuid,
                    "serialNumber": "THUNDER-DEV-004",
                    "displayName": "THUNDER 研发机 004",
                    "modelCode": "THUNDER 01",
                }
            ],
            detected_tunnel_port=22004,
        )
        self.assertIsNotNone(retained)
        self.assertEqual(retained["existingNumber"], 4)
        self.assertEqual(retained["existingSerial"], "THUNDER-DEV-004")
        self.assertEqual(retained["existingTunnelPort"], 22004)

        # Offline CA local CSR signing & CA-free ECS registration round-trip
        from cryptography import x509 as _x509
        from cryptography.hazmat.primitives import hashes as _hashes, serialization as _ser
        from cryptography.hazmat.primitives.asymmetric import ec as _ec
        from cryptography.x509.oid import NameOID as _NameOID, ExtendedKeyUsageOID as _EKU
        import datetime as _dt

        _ca_key = _ec.generate_private_key(_ec.SECP256R1())
        _ca_subj = _x509.Name([_x509.NameAttribute(_NameOID.COMMON_NAME, "DOSO Test CA")])
        _now = _dt.datetime.now(_dt.timezone.utc)
        _ca_cert = (
            _x509.CertificateBuilder()
            .subject_name(_ca_subj)
            .issuer_name(_ca_subj)
            .public_key(_ca_key.public_key())
            .serial_number(_x509.random_serial_number())
            .not_valid_before(_now - _dt.timedelta(minutes=5))
            .not_valid_after(_now + _dt.timedelta(days=30))
            .add_extension(_x509.BasicConstraints(ca=True, path_length=None), critical=True)
            .sign(_ca_key, _hashes.SHA256())
        )
        _dev_key = _ec.generate_private_key(_ec.SECP256R1())
        _dev_csr = (
            _x509.CertificateSigningRequestBuilder()
            .subject_name(_x509.Name([_x509.NameAttribute(_NameOID.COMMON_NAME, dev_uuid)]))
            .sign(_dev_key, _hashes.SHA256())
        )
        _signed_pem = console.provision_ops.sign_device_csr_locally(
            device_id=dev_uuid,
            csr_pem=_dev_csr.public_bytes(_ser.Encoding.PEM).decode("utf-8"),
            ca_cert_pem=_ca_cert.public_bytes(_ser.Encoding.PEM).decode("utf-8"),
            ca_key_pem=_ca_key.private_bytes(
                _ser.Encoding.PEM, _ser.PrivateFormat.PKCS8, _ser.NoEncryption()
            ).decode("utf-8"),
        )
        _loaded = _x509.load_pem_x509_certificate(_signed_pem.encode("utf-8"))
        self.assertEqual(
            _loaded.subject.get_attributes_for_oid(_NameOID.COMMON_NAME)[0].value,
            dev_uuid,
        )
        self.assertIn(
            _EKU.CLIENT_AUTH,
            _loaded.extensions.get_extension_for_class(_x509.ExtendedKeyUsage).value,
        )
        _reg_script = console.provision_ops.build_ecs_register_script(
            dev_uuid,
            "-----BEGIN PUBLIC KEY-----\nBBB\n-----END PUBLIC KEY-----\n",
        )
        self.assertIn(dev_uuid, _reg_script)
        self.assertNotIn("CAkey", _reg_script)
        _reg_parsed = console.provision_ops.parse_ecs_bundle_output(
            f"ok\n{console.provision_ops.ECS_REGISTER_BEGIN}\n"
            + json.dumps({"deviceId": dev_uuid, "registered": True, "caCrt": "", "gatewaySigningPub": ""})
            + f"\n{console.provision_ops.ECS_REGISTER_END}\n"
        )
        self.assertTrue(_reg_parsed["registered"])
        self.assertEqual(_reg_parsed["deviceId"], dev_uuid)

        # Aliyun DescribeInvocationResults returns InvocationStatus="Success" on real ECS
        with (
            mock.patch.object(console.provision_ops.time, "sleep", return_value=None),
            mock.patch.object(
                console.provision_ops,
                "_aliyun_ecs_rpc",
                side_effect=[
                    {"InvokeId": "t-live-ok"},
                    {
                        "Invocation": {
                            "InvocationResults": {
                                "InvocationResult": [
                                    {
                                        "InvocationStatus": "Success",
                                        "ExitCode": 0,
                                        "Output": (
                                            f"{console.provision_ops.ECS_REGISTER_BEGIN}\n"
                                            + json.dumps({"deviceId": dev_uuid, "registered": True, "caCrt": "", "gatewaySigningPub": ""})
                                            + f"\n{console.provision_ops.ECS_REGISTER_END}\n"
                                        ),
                                    }
                                ]
                            }
                        }
                    },
                ],
            ),
        ):
            _ecs_live = console.provision_ops.run_ecs_issue_via_cloud_assistant(
                {"DOSO_ECS_INSTANCE_ID": "i-test"}, "#!/bin/bash\necho ok\n"
            )
            self.assertEqual(_ecs_live["invokeId"], "t-live-ok")
            self.assertTrue(_ecs_live["registered"])

        # Bare-robot zero-manual provisioning fetches missing doso-ota & doso-cloud-link binaries
        bare_probe = {
            "host": "192.168.66.195",
            "hostname": "bare-jetson",
            "arch": "aarch64",
            "hardwareRevision": "jetson-xavier-nx",
            "model": "THUNDER 01",
            "brainstemVersion": "0.0.6",
            "hasOtaBin": False,
            "hasCloudLinkBin": False,
            "hasFrpcBin": False,
            "hasDeviceCert": False,
            "existingValidUuid": "",
            "suggestedNumber": 5,
            "suggestedSerial": "THUNDER-DEV-005",
            "suggestedDisplayName": "THUNDER 研发机 005",
            "suggestedTunnelPort": 22005,
        }
        dummy_ssh_cm = mock.MagicMock()
        dummy_ssh_cm.__enter__.return_value = mock.MagicMock()
        dummy_ssh_cm.__exit__.return_value = False
        mock_cfg = {
            "DOSO_OTA_CLOUD_URL": "https://api.dosorobotics.com/ota",
            "DOSO_RELEASE_API_TOKEN": "tok-test",
            "DOSO_DEFAULT_MODEL": "THUNDER 01",
            "DOSO_DEFAULT_OWNER_EMAIL": "ops@example.com",
            "DOSO_ECS_ACCESS_KEY_ID": "ak-test",
            "DOSO_ECS_ACCESS_KEY_SECRET": "sk-test",
            "DOSO_ECS_INSTANCE_ID": "i-test",
        }
        mock_ops = mock.MagicMock()
        with (
            mock.patch.object(console.provision_ops, "probe_robot", return_value=bare_probe),
            mock.patch.object(console.provision_ops, "find_local_mqtt_ca_assets", return_value=None),
            mock.patch.object(console.provision_ops, "_upsert_swas_inventory", return_value="ok"),
            mock.patch.object(
                console.provision_ops,
                "_fetch_swas_ota_and_tunnel_assets",
                return_value={
                    "otaPubPem": "-----BEGIN PUBLIC KEY-----\nPUB\n-----END PUBLIC KEY-----\n",
                    "otaToken": "tok-test",
                    "frpToken": "a" * 32,
                    "frpcBytes": fake_aarch64_elf,
                    "otaBinBytes": fake_aarch64_elf,
                    "cloudLinkBinBytes": fake_aarch64_elf,
                },
            ) as mock_fetch,
            mock.patch.object(console.robot_ops, "open_robot_ssh", return_value=dummy_ssh_cm),
            mock.patch.object(
                console.provision_ops,
                "_install_ota_on_robot",
                return_value={
                    "state": "active",
                    "installedBinary": True,
                    "installedUnit": True,
                    "supportsLanSignedOnly": False,
                    "cleanedBrainstemEnvKeys": ["DOSO_FIRMWARE_VERSION"],
                },
            ) as mock_ota_inst,
            mock.patch.object(console.provision_ops, "_install_tunnel_on_robot", return_value="active"),
            mock.patch.object(
                console.provision_ops,
                "_ensure_cloud_link_runtime_on_robot",
                return_value={"installedBinary": True, "installedUnit": True, "installedDropin": True},
            ) as mock_cl_inst,
            mock.patch.object(
                console.provision_ops,
                "_generate_keys_on_robot",
                return_value=(
                    "-----BEGIN CERTIFICATE REQUEST-----\nCSR\n-----END CERTIFICATE REQUEST-----\n",
                    "-----BEGIN PUBLIC KEY-----\nPUB\n-----END PUBLIC KEY-----\n",
                ),
            ),
            mock.patch.object(
                console.provision_ops,
                "run_ecs_issue_via_cloud_assistant",
                return_value={
                    "invokeId": "t-auto-1",
                    "deviceId": dev_uuid,
                    "deviceCrt": "-----BEGIN CERTIFICATE-----\nCRT\n-----END CERTIFICATE-----\n",
                    "caCrt": "-----BEGIN CERTIFICATE-----\nCA\n-----END CERTIFICATE-----\n",
                    "gatewaySigningPub": "-----BEGIN PUBLIC KEY-----\nGW\n-----END PUBLIC KEY-----\n",
                },
            ),
            mock.patch.object(
                console.provision_ops,
                "finish_mqtt_on_robot",
                return_value={
                    "ok": True,
                    "serviceState": "active",
                    "mqttConnected": True,
                    "steps": [{"step": "安装连云证书并验通通道", "status": "ok", "detail": "doso-cloud-link: active · 已连通云端"}],
                },
            ),
        ):
            prov_res = console.provision_ops.provision_robot(
                mock_cfg,
                mock_ops,
                {"host": "192.168.66.195", "username": "bsrl1", "password": "pw", "deviceId": dev_uuid},
            )
            self.assertEqual(prov_res["ecsStatus"], "completed")
            mock_fetch.assert_called_once()
            fetch_kwargs = mock_fetch.call_args.kwargs
            self.assertTrue(fetch_kwargs["need_ota_bytes"])
            self.assertTrue(fetch_kwargs["need_cloud_link_bytes"])
            self.assertIs(mock_ota_inst.call_args.kwargs["ota_bin_bytes"], fake_aarch64_elf)
            self.assertIs(mock_cl_inst.call_args.kwargs["cloud_link_bin_bytes"], fake_aarch64_elf)
            step_titles = [s["step"] for s in prov_res["steps"]]
            self.assertIn("自动补装连云组件", step_titles)
            self.assertIn("ECS 云助手自动签发证书并写 ACL", step_titles)

        # API route wiring (mocked SSH)
        with mock.patch.object(
            console.provision_ops,
            "probe_robot",
            return_value={
                "host": "192.168.66.191",
                "hostname": "ubuntu",
                "arch": "aarch64",
                "hardwareRevision": "jetson-xavier-nx",
                "suggestedNumber": 4,
                "suggestedSerial": "THUNDER-DEV-004",
                "suggestedTunnelPort": 22004,
            },
        ):
            st_p, probed = self._req(
                "POST",
                "/api/provision/probe",
                body={"host": "192.168.66.191", "username": "bsrl1", "password": "pw"},
            )
            self.assertEqual(st_p, 200)
            self.assertEqual(probed["suggestedNumber"], 4)

    def test_unified_fleet_anomalies_and_batch_ops(self) -> None:
        self._configure_console()

        # Verify anomaly diagnosis covers motor fault, failed OTA, unregistered OTA, and healthy dogs
        unified = console.fleet_ops.build_unified_fleet(
            registered_devices=[
                {
                    "deviceId": "13131313-1313-4131-8131-131313131313",
                    "model": "THUNDER 01",
                    "hardwareRevision": "rdk-s100p",
                    "enabled": True,
                    "ring": "canary",
                    "tags": ["dog3"],
                }
            ],
            ota_statuses=[
                {
                    "deviceId": "13131313-1313-4131-8131-131313131313",
                    "lastSeenAgeMs": 5000,
                    "firmwareVersion": "0.0.4",
                    "brainstemReady": True,
                    "strategyReady": True,
                    "canReadOnly": False,
                }
            ],
            jobs=[
                {
                    "jobId": "j1",
                    "deviceId": "13131313-1313-4131-8131-131313131313",
                    "releaseId": "rel-1",
                    "phase": "failed",
                    "message": "checksum_mismatch",
                    "updatedAtMs": 1000,
                }
            ],
            releases=[],
            swas_snapshot={
                "available": True,
                "tunnelPorts": [22003],
                "inventory": [
                    {
                        "deviceId": "13131313-1313-4131-8131-131313131313",
                        "serialNumber": "THUNDER-DEV-003",
                        "displayName": "THUNDER 研发机 003",
                        "modelCode": "THUNDER 01",
                        "isSimulated": False,
                        "ownerEmail": "995632531@qq.com",
                        "remoteState": {
                            "enabled": True,
                            "gatewayReachable": True,
                            "latest": {
                                "report": {
                                    "status": {
                                        "control": {"criticalMotorFault": False, "motorOutputEnabled": False}
                                    }
                                }
                            },
                        },
                    },
                    {
                        "deviceId": "d82a831a-2e86-4b46-975b-3d42473583b7",
                        "serialNumber": "THUNDER-DEV-001",
                        "displayName": "THUNDER 研发机 001",
                        "modelCode": "THUNDER 01",
                        "isSimulated": False,
                        "ownerEmail": "995632531@qq.com",
                        "remoteState": {"enabled": True, "gatewayReachable": False},
                    },
                ],
            },
        )
        self.assertEqual(unified["summary"]["totalReal"], 2)
        self.assertEqual(unified["summary"]["anomalyCount"], 2)
        dog3 = next(d for d in unified["fleet"] if d["serialNumber"] == "THUNDER-DEV-003")
        self.assertEqual(dog3["tunnelPort"], 22003)
        self.assertEqual(dog3["healthLevel"], "critical")
        self.assertTrue(any(a["code"] == "ota_failed" for a in dog3["anomalies"]))
        dog1 = next(d for d in unified["fleet"] if d["serialNumber"] == "THUNDER-DEV-001")
        self.assertTrue(any(a["code"] == "ota_unregistered" for a in dog1["anomalies"]))

        # Batch ring update via API
        st_br, br = self._req(
            "POST",
            "/api/fleet/batch-ring",
            body={"deviceIds": ["dog-01"], "ring": "prod"},
        )
        self.assertEqual(st_br, 200)
        self.assertTrue(br["results"][0]["ok"])
        self.assertEqual(self.cloud_state.registered_devices["dog-01"]["ring"], "prod")

        # Accounts RBAC route (mocked)
        with mock.patch.object(
            console.fleet_ops,
            "list_accounts",
            return_value={"accounts": [{"id": "u1", "email": "995632531@qq.com", "appRole": "admin"}], "primaryAdminEmail": "995632531@qq.com"},
        ):
            st_acc, acc = self._req("GET", "/api/accounts")
            self.assertEqual(st_acc, 200)
            self.assertEqual(acc["accounts"][0]["email"], "995632531@qq.com")

    def test_cloud_ops_allowlists_and_oss_routes(self) -> None:
        self._configure_console()
        co = console.cloud_ops

        # Allowlist enforcement: permitted targets pass, critical targets rejected
        self.assertEqual(
            co.validate_cloud_service_action("systemd", "doso-ota-release.service", "restart"),
            ("systemd", "doso-ota-release.service", "restart"),
        )
        self.assertEqual(
            co.validate_cloud_service_action("systemd", "nginx.service", "reload"),
            ("systemd", "nginx.service", "reload"),
        )
        self.assertEqual(
            co.validate_cloud_service_action("docker", "supabase-edge-functions", "restart"),
            ("docker", "supabase-edge-functions", "restart"),
        )
        with self.assertRaises(co.CloudOpsError):
            co.validate_cloud_service_action("docker", "supabase-db", "restart")
        with self.assertRaises(co.CloudOpsError):
            co.validate_cloud_service_action("systemd", "sshd.service", "restart")
        with self.assertRaises(co.CloudOpsError):
            co.validate_cloud_service_action("systemd", "nginx.service", "stop")

        # HTTP route rejects restarting supabase-db with 400
        st_bad, bad = self._req(
            "POST",
            "/api/cloud/service",
            body={"kind": "docker", "name": "supabase-db", "action": "restart"},
        )
        self.assertEqual(st_bad, 400)
        self.assertIn("安全保护", bad["error"])

        # OSS key validation & XML parser
        self.assertEqual(co.validate_oss_key("/files/demo.bin"), "files/demo.bin")
        with self.assertRaises(co.CloudOpsError):
            co.validate_oss_key("../etc/passwd")
        with self.assertRaises(co.CloudOpsError):
            co.validate_oss_key("files\\bad.bin")

        sample_xml = b"""<?xml version="1.0" encoding="UTF-8"?>
        <ListBucketResult xmlns="http://doc.s3.amazonaws.com/2006-03-01">
          <IsTruncated>false</IsTruncated>
          <Contents>
            <Key>firmware/stable/brainstem-1.0.0.tar.gz</Key>
            <LastModified>2026-11-28T01:00:00.000Z</LastModified>
            <ETag>"abc123"</ETag>
            <Size>4096</Size>
            <StorageClass>Standard</StorageClass>
          </Contents>
          <Contents>
            <Key>apps/android/prod/doso-prod-0.2.0-57.apk</Key>
            <LastModified>2026-11-28T02:00:00.000Z</LastModified>
            <ETag>"def456"</ETag>
            <Size>1048576</Size>
            <StorageClass>Standard</StorageClass>
          </Contents>
          <Contents>
            <Key>files/temp-qa.txt</Key>
            <LastModified>2026-11-27T12:00:00.000Z</LastModified>
            <ETag>"ghi789"</ETag>
            <Size>32</Size>
            <StorageClass>Standard</StorageClass>
          </Contents>
        </ListBucketResult>"""
        parsed_items, trunc, tok = co.parse_oss_list_xml(sample_xml)
        self.assertFalse(trunc)
        self.assertEqual(tok, "")
        self.assertEqual(len(parsed_items), 3)

        # Register a prod Android release in mock cloud so it's protected
        self.cloud_state.android["prod"] = {
            "channel": "prod",
            "versionName": "0.2.0",
            "versionCode": 57,
            "objectKey": "apps/android/prod/doso-prod-0.2.0-57.apk",
            "apkSha256": "0" * 64,
            "apkSizeBytes": 1048576,
        }

        with mock.patch.object(co, "_oss_list_page", return_value=(parsed_items, False, "")):
            st_list, listed = self._req("GET", "/api/cloud/oss/list")
            self.assertEqual(st_list, 200)
            self.assertEqual(listed["totalCount"], 3)
            by_key = {o["key"]: o for o in listed["objects"]}
            self.assertTrue(by_key["firmware/stable/brainstem-1.0.0.tar.gz"]["protected"])
            self.assertTrue(by_key["apps/android/prod/doso-prod-0.2.0-57.apk"]["protected"])
            self.assertFalse(by_key["files/temp-qa.txt"]["protected"])

        # Presigned URL route works cleanly and never leaks secret
        st_sig, sig = self._req(
            "POST",
            "/api/cloud/oss/presign",
            body={"objectKey": "files/temp-qa.txt", "ttlSeconds": 900},
        )
        self.assertEqual(st_sig, 200)
        self.assertIn("https://test-bucket.oss-cn-shanghai.aliyuncs.com/files/temp-qa.txt?", sig["url"])
        self.assertIn("Signature=", sig["url"])
        self.assertNotIn("SuperSecretOssKey987654321", sig["url"])

        # Protected prod APK & stable firmware delete MUST be blocked
        st_del_prot, del_prot = self._req(
            "POST",
            "/api/cloud/oss/delete",
            body={"objectKey": "apps/android/prod/doso-prod-0.2.0-57.apk"},
        )
        self.assertEqual(st_del_prot, 400)
        self.assertIn("受保护", del_prot["error"])

        st_del_stab, _ = self._req(
            "POST",
            "/api/cloud/oss/delete",
            body={"objectKey": "firmware/stable/brainstem-1.0.0.tar.gz"},
        )
        self.assertEqual(st_del_stab, 400)

        # Unprotected file upload via /api/uploads -> /api/cloud/oss/upload & delete
        st_up_raw, up_rec = self._req(
            "POST",
            "/api/uploads",
            raw_bytes=b"hello-oss-console",
            headers={"X-Upload-Filename": "note.txt"},
        )
        self.assertEqual(st_up_raw, 201)
        with mock.patch.object(
            console.ops,
            "upload_to_oss",
            return_value={"objectKey": "files/note.txt", "sizeBytes": 17, "sha256": up_rec["sha256"], "uploaded": True},
        ):
            st_oss_up, oss_up = self._req(
                "POST",
                "/api/cloud/oss/upload",
                body={"sourceMode": "upload", "uploadId": up_rec["uploadId"], "prefixDir": "files/"},
            )
            self.assertEqual(st_oss_up, 200)
            self.assertEqual(oss_up["objectKey"], "files/note.txt")
            self.assertIn("Signature=", oss_up["signedUrl"])

        with mock.patch.object(console.ops, "oss_request", return_value=(204, {}, b"")):
            st_del_ok, del_ok = self._req(
                "POST",
                "/api/cloud/oss/delete",
                body={"objectKey": "files/temp-qa.txt"},
            )
            self.assertEqual(st_del_ok, 200)
            self.assertTrue(del_ok["deleted"])

        # GitHub Release import (Plan B) validation, listing route & publish pipeline
        self.assertEqual(co.validate_github_repo("Kitjesen/brainstem"), "Kitjesen/brainstem")
        with self.assertRaises(co.CloudOpsError):
            co.validate_github_repo("bad repo/../../x")

        mock_gh_list = {
            "repo": "Kitjesen/brainstem",
            "authSource": "config",
            "releases": [
                {
                    "id": 1,
                    "tagName": "v0.0.5",
                    "version": "0.0.5",
                    "name": "DOSO Brainstem v0.0.5",
                    "prerelease": False,
                    "suggestedChannel": "stable",
                    "publishedAt": "2026-11-27T19:42:59Z",
                    "htmlUrl": "https://github.com/Kitjesen/brainstem/releases/tag/v0.0.5",
                    "assets": [
                        {
                            "id": 801816213,
                            "name": "doso-brainstem-v0.0.5-linux-arm64.tar.gz",
                            "sizeBytes": 4938587,
                            "sha256": "a" * 64,
                        }
                    ],
                }
            ],
        }
        with mock.patch.object(co, "list_github_releases", return_value=mock_gh_list):
            st_gh, gh_data = self._req("GET", "/api/github/releases?repo=Kitjesen/brainstem")
            self.assertEqual(st_gh, 200)
            self.assertEqual(gh_data["releases"][0]["tagName"], "v0.0.5")

        def _fake_gh_dl(cfg: Any, repo: str, asset_id: int, dest: Path, expected_sha256: str = "") -> dict[str, Any]:
            content = b"fake-tar-gz-payload-from-github"
            dest.write_bytes(content)
            return {"path": str(dest), "sizeBytes": len(content), "sha256": hashlib.sha256(content).hexdigest()}

        with (
            mock.patch.object(co, "download_github_release_asset", side_effect=_fake_gh_dl),
            mock.patch.object(
                console.ops,
                "upload_to_oss",
                return_value={"objectKey": "firmware/stable/brainstem-0.0.5-stable-s205/brainstem.tar.gz", "uploaded": True},
            ),
        ):
            st_pub_gh, pub_gh = self._req(
                "POST",
                "/api/releases/publish",
                body={
                    "artifactType": "brainstem_release",
                    "channel": "stable",
                    "version": "0.0.5",
                    "sequence": 205,
                    "releaseId": "brainstem-0.0.5-stable-s205",
                    "sourceMode": "github",
                    "githubRepo": "Kitjesen/brainstem",
                    "githubAssetId": 801816213,
                    "githubAssetName": "doso-brainstem-v0.0.5-linux-arm64.tar.gz",
                    "dispatchMode": "none",
                },
            )
            self.assertEqual(st_pub_gh, 200)
            self.assertEqual(pub_gh["releaseId"], "brainstem-0.0.5-stable-s205")
            self.assertEqual(pub_gh["steps"][0]["step"], "download")

        # Cloud command guardrails & protected cloud file path guards
        self.assertEqual(co.validate_cloud_command("df -h"), "df -h")
        for dangerous in ("rm -rf /", "sudo shutdown -h now", "reboot", "mkfs.ext4 /dev/sda1"):
            with self.assertRaises(co.CloudOpsError):
                co.validate_cloud_command(dangerous)

        st_exec_bad, exec_bad = self._req("POST", "/api/cloud/exec", body={"command": "rm -rf /"})
        self.assertEqual(st_exec_bad, 400)
        self.assertIn("高危", exec_bad["error"])

        with mock.patch.object(
            co,
            "cloud_exec_command",
            return_value={
                "ok": True,
                "exitCode": 0,
                "command": "pwd",
                "cwd": "/opt/doso",
                "nextCwd": "/opt/doso",
                "stdout": "/opt/doso",
                "stderr": "",
                "durationMs": 12,
                "truncated": False,
            },
        ):
            st_exec, exec_res = self._req("POST", "/api/cloud/exec", body={"command": "pwd", "cwd": "/opt/doso"})
            self.assertEqual(st_exec, 200)
            self.assertEqual(exec_res["stdout"], "/opt/doso")

        st_del_cprot, cprot = self._req("POST", "/api/cloud/files/delete", body={"path": "/var/lib/doso-ota-release"})
        self.assertEqual(st_del_cprot, 400)
        self.assertIn("受保护", cprot["error"])

    def test_fast_overview_nonblocking_swas_and_background_hydration(self) -> None:
        self._configure_console()
        import time as _time

        swas_started = threading.Event()
        swas_release = threading.Event()

        def _slow_swas(_cfg: dict[str, str]) -> dict[str, Any]:
            swas_started.set()
            swas_release.wait(timeout=3.0)
            return {
                "available": True,
                "tunnelPorts": [22003],
                "inventory": [
                    {
                        "deviceId": "dog-01",
                        "serialNumber": "THUNDER-DEV-003",
                        "displayName": "THUNDER 研发机 003",
                        "modelCode": "THUNDER 01",
                        "isSimulated": False,
                        "ownerEmail": "ops@example.com",
                        "remoteState": {"enabled": True, "gatewayReachable": True},
                    }
                ],
            }

        prev_disable = os.environ.get("DOSO_OTA_CONSOLE_DISABLE_SWAS")
        os.environ["DOSO_OTA_CONSOLE_DISABLE_SWAS"] = "0"
        try:
            with mock.patch.object(console.fleet_ops, "fetch_swas_fleet_snapshot", side_effect=_slow_swas):
                t0 = _time.monotonic()
                st_fast, ov_fast = self._req("GET", "/api/overview?fast=1")
                elapsed = _time.monotonic() - t0
                self.assertEqual(st_fast, 200)
                self.assertTrue(ov_fast["swasPending"])
                self.assertTrue(ov_fast["cloudReachable"])
                self.assertEqual(len(ov_fast["devices"]), 1)
                self.assertLess(elapsed, 1.5, f"fast overview blocked for {elapsed:.2f}s")
                self.assertTrue(swas_started.wait(timeout=1.0))

                # Release slow SWAS probe and confirm cache hydrates cleanly
                swas_release.set()
                deadline = _time.monotonic() + 2.0
                hydrated = None
                while _time.monotonic() < deadline:
                    st_next, ov_next = self._req("GET", "/api/overview?fast=1")
                    self.assertEqual(st_next, 200)
                    if not ov_next.get("swasPending"):
                        hydrated = ov_next
                        break
                    _time.sleep(0.05)
                self.assertIsNotNone(hydrated, "background SWAS cache never hydrated")
                assert hydrated is not None
                self.assertEqual(hydrated["tunnelPorts"], [22003])
                self.assertEqual(hydrated["fleet"][0]["serialNumber"], "THUNDER-DEV-003")

            # Verify bare TimeoutError in urllib.request.urlopen never crashes /api/overview with HTTP 500
            self.console_srv.console_ctx.invalidate_caches()
            real_urlopen = urllib.request.urlopen

            def _timeout_cloud(req: Any, *args: Any, **kwargs: Any) -> Any:
                target_url = req.full_url if hasattr(req, "full_url") else str(req)
                if target_url.startswith(self.cloud_url):
                    raise TimeoutError("The read operation timed out")
                return real_urlopen(req, *args, **kwargs)

            with mock.patch.object(console.urllib.request, "urlopen", side_effect=_timeout_cloud):
                st_to, ov_to = self._req("GET", "/api/overview?fast=1")
                self.assertEqual(st_to, 200)
                self.assertFalse(ov_to["cloudReachable"])
                self.assertTrue(any("超时" in w for w in ov_to["warnings"]))
        finally:
            if prev_disable is None:
                os.environ.pop("DOSO_OTA_CONSOLE_DISABLE_SWAS", None)
            else:
                os.environ["DOSO_OTA_CONSOLE_DISABLE_SWAS"] = prev_disable

    def test_robot_can_mapping_helpers_and_api(self) -> None:
        ro = console.robot_ops
        env_sample = "DOSO_HAL_BACKEND=socketcan\nDOSO_CAN_IFACES=can0,can1,can2,can3\nDOSO_HARDWARE_CONFIG=/etc/doso/thunder_v4.yaml\n"
        yaml_sample = "robot_model: thunder_v4\n\ncan_buses:\n  fr: can0\n  fl: can1\n  rr: can2\n  rl: can3\n\ndevices:\n  imu_port: /dev/imu\n"
        parsed = ro.parse_can_mapping(env_sample, yaml_sample, "1-2.3.4 can0 FR\n")
        self.assertEqual(parsed["source"], "env")
        self.assertEqual(parsed["mapping"], {"fr": "can0", "fl": "can1", "rr": "can2", "rl": "can3"})
        self.assertEqual(parsed["usbMap"][0]["usbPort"], "1-2.3.4")

        # Duplicate CAN channel must be rejected
        with self.assertRaises(ro.RobotOpsError):
            ro.validate_can_mapping({"fr": "can0", "fl": "can0", "rr": "can2", "rl": "can3"})
        with self.assertRaises(ro.RobotOpsError):
            ro.validate_can_mapping({"fr": "can0", "fl": "can1", "rr": "can2", "rl": "eth0"})

        # Round-trip env & yaml updates preserve unrelated sections
        new_map = {"fr": "can0", "fl": "can2", "rr": "can1", "rl": "can3"}
        updated_env = ro.apply_can_mapping_to_env(env_sample, new_map)
        self.assertIn("DOSO_CAN_IFACES=can0,can2,can1,can3", updated_env)
        self.assertIn("DOSO_HAL_BACKEND=socketcan", updated_env)

        updated_yaml = ro.apply_can_mapping_to_yaml(yaml_sample, new_map)
        self.assertIn("  fl: can2", updated_yaml)
        self.assertIn("  rr: can1", updated_yaml)
        self.assertIn("imu_port: /dev/imu", updated_yaml)
        self.assertEqual(ro.parse_can_mapping("", updated_yaml)["mapping"], new_map)

        # HTTP endpoints /api/ops/can/get and /api/ops/can/set
        with mock.patch.object(
            ro,
            "get_can_config",
            return_value={
                "mapping": {"fr": "can0", "fl": "can1", "rr": "can2", "rl": "can3"},
                "source": "env",
                "interfaces": [{"iface": "can0", "state": "UP", "alias": "FR"}],
            },
        ):
            st_g, data_g = self._req("POST", "/api/ops/can/get", body={"target": {"mode": "direct", "host": "192.168.66.190"}})
            self.assertEqual(st_g, 200)
            self.assertEqual(data_g["mapping"]["fl"], "can1")

        st_bad, bad_res = self._req(
            "POST",
            "/api/ops/can/set",
            body={
                "target": {"mode": "direct", "host": "192.168.66.190"},
                "mapping": {"fr": "can0", "fl": "can0", "rr": "can2", "rl": "can3"},
            },
        )
        self.assertEqual(st_bad, 400)
        self.assertIn("重复", bad_res["error"])

        with mock.patch.object(
            ro,
            "update_can_config",
            return_value={"saved": True, "mapping": new_map, "envValue": "can0,can2,can1,can3", "restarted": True},
        ):
            st_s, data_s = self._req(
                "POST",
                "/api/ops/can/set",
                body={
                    "target": {"mode": "direct", "host": "192.168.66.190"},
                    "mapping": new_map,
                    "restartBrainstem": True,
                },
            )
            self.assertEqual(st_s, 200)
            self.assertEqual(data_s["envValue"], "can0,can2,can1,can3")

    def test_oss_cleanup_unused_and_config_export_import(self) -> None:
        self._configure_console()

        # Populate live cloud state with one stable release, one qa release, and one qa Android APK.
        self.cloud_state.releases["brainstem-1.0.0-stable"] = {
            "releaseId": "brainstem-1.0.0-stable",
            "version": "1.0.0",
            "sequence": 100,
            "channel": "stable",
            "model": "THUNDER 01",
            "hardwareRevision": "arm64-universal",
            "artifactSizeBytes": 1024,
            "artifactSha256": "a" * 64,
            "artifactType": "brainstem_release",
            "objectKey": "firmware/stable/brainstem-1.0.0-stable/brainstem.tar.gz",
        }
        self.cloud_state.releases["brainstem-1.1.0-qa"] = {
            "releaseId": "brainstem-1.1.0-qa",
            "version": "1.1.0",
            "sequence": 101,
            "channel": "qa",
            "model": "THUNDER 01",
            "hardwareRevision": "arm64-universal",
            "artifactSizeBytes": 1024,
            "artifactSha256": "b" * 64,
            "artifactType": "brainstem_release",
            "objectKey": "firmware/qa/brainstem-1.1.0-qa/brainstem.tar.gz",
        }
        self.cloud_state.android["qa"] = {
            "channel": "qa",
            "versionName": "0.0.7",
            "versionCode": 7,
            "objectKey": "apps/android/qa/doso-qa-0.0.7-7.apk",
            "apkSizeBytes": 2048,
            "apkSha256": "c" * 64,
        }

        sample_xml = b"""<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult>
  <IsTruncated>false</IsTruncated>
  <Contents><Key>firmware/stable/brainstem-1.0.0-stable/brainstem.tar.gz</Key><Size>1024</Size><LastModified>2026-11-28T00:00:00Z</LastModified></Contents>
  <Contents><Key>firmware/qa/brainstem-1.1.0-qa/brainstem.tar.gz</Key><Size>1024</Size><LastModified>2026-11-28T00:00:00Z</LastModified></Contents>
  <Contents><Key>firmware/bootstrap/doso-ota-aarch64.bin</Key><Size>6350328</Size><LastModified>2026-11-28T00:00:00Z</LastModified></Contents>
  <Contents><Key>apps/android/qa/doso-qa-0.0.7-7.apk</Key><Size>2048</Size><LastModified>2026-11-28T00:00:00Z</LastModified></Contents>
  <Contents><Key>firmware/qa/old-orphan/brainstem.tar.gz</Key><Size>4096</Size><LastModified>2026-11-20T00:00:00Z</LastModified></Contents>
  <Contents><Key>files/scratch-note.txt</Key><Size>128</Size><LastModified>2026-11-20T00:00:00Z</LastModified></Contents>
</ListBucketResult>"""

        # Direct delete of bootstrap agent must be rejected
        st_boot_del, boot_err = self._req(
            "POST",
            "/api/cloud/oss/delete",
            body={"objectKey": "firmware/bootstrap/doso-ota-aarch64.bin"},
        )
        self.assertEqual(st_boot_del, 400)
        self.assertIn("离线引导服务", boot_err["error"])

        deleted_calls: list[str] = []

        def fake_oss_delete(**kwargs: Any) -> tuple[int, dict[str, str], bytes]:
            deleted_calls.append(kwargs["object_key"])
            return 204, {}, b""

        parsed_items, _, _ = console.cloud_ops.parse_oss_list_xml(sample_xml)
        with (
            mock.patch.object(console.cloud_ops, "_oss_list_page", return_value=(parsed_items, False, "")),
            mock.patch.object(console.ops, "oss_request", side_effect=fake_oss_delete),
        ):
            st_dry, dry = self._req("POST", "/api/cloud/oss/cleanup-unused", body={"dryRun": True})
            self.assertEqual(st_dry, 200)
            self.assertEqual(dry["candidateCount"], 2)
            self.assertEqual(dry["skippedCount"], 4)
            self.assertEqual(
                sorted(c["key"] for c in dry["candidates"]),
                ["files/scratch-note.txt", "firmware/qa/old-orphan/brainstem.tar.gz"],
            )

            st_clean, cleaned = self._req("POST", "/api/cloud/oss/cleanup-unused", body={})
            self.assertEqual(st_clean, 200)
            self.assertEqual(cleaned["deletedCount"], 2)
            self.assertEqual(cleaned["deletedBytes"], 4224)
            self.assertEqual(cleaned["skippedCount"], 4)
            self.assertEqual(
                sorted(deleted_calls),
                ["files/scratch-note.txt", "firmware/qa/old-orphan/brainstem.tar.gz"],
            )

        # Config export must reject requests missing X-DOSO-Console header
        raw_req = urllib.request.Request(self.base_url + "/api/config/export", method="GET")
        with self.assertRaises(urllib.error.HTTPError) as ctx_err:
            urllib.request.urlopen(raw_req, timeout=5)
        self.assertEqual(ctx_err.exception.code, 403)

        # Export -> Import round-trip into a fresh ConfigStore
        st_exp, bundle = self._req("GET", "/api/config/export")
        self.assertEqual(st_exp, 200)
        self.assertEqual(bundle["format"], "doso-ota-console-config")
        self.assertEqual(bundle["config"]["DOSO_RELEASE_API_TOKEN"], self.cloud_state.expected_token)

        bundle["config"]["DOSO_DEFAULT_MODEL"] = "THUNDER 02-IMPORT"
        st_imp, imp_res = self._req("POST", "/api/config/import", body=bundle)
        self.assertEqual(st_imp, 200)
        self.assertIn("DOSO_DEFAULT_MODEL", imp_res["importedKeys"])
        self.assertEqual(imp_res["config"]["defaultModel"], "THUNDER 02-IMPORT")
        self.assertTrue(imp_res["config"]["tokenConfigured"])
        self.assertTrue(imp_res["config"]["ossConfigured"])

    def test_publish_and_bundle_support_requires_min_app_version_and_policy_packages(self) -> None:
        self._configure_console()
        with tempfile.TemporaryDirectory() as src_tmp:
            pol_dir = Path(src_tmp) / "flat-policy"
            pol_dir.mkdir()
            (pol_dir / "policy.yaml").write_text("name: flat-v2\nfile: model.onnx\n", encoding="utf-8")
            (pol_dir / "model.onnx").write_bytes(b"fake-onnx-v2")

            st_pub, pub_res = self._req(
                "POST",
                "/api/releases/publish",
                body={
                    "artifactType": "policy_package",
                    "policySlot": "flat",
                    "channel": "stable",
                    "version": "1.2.0",
                    "sequence": 90,
                    "releaseId": "policy-flat-1.2.0-stable-s90",
                    "sourceMode": "local_dir",
                    "localPath": str(pol_dir),
                    "minAppVersion": "v0.0.9",
                    "requires": "brainstem>=0.0.7, voice=0.1.0",
                    "skipUpload": True,
                    "dryRun": False,
                },
            )
            self.assertEqual(st_pub, 200)
            self.assertEqual(pub_res["release"]["minAppVersion"], "0.0.9")
            self.assertEqual(
                pub_res["release"]["requires"],
                {"brainstem": "0.0.7", "voice": "0.1.0"},
            )

        st_bnd, bnd_res = self._req(
            "POST",
            "/api/releases/bundle",
            body={
                "releaseId": "bundle-2.0.0-stable-s91",
                "version": "2.0.0",
                "sequence": 91,
                "channel": "stable",
                "sourceReleaseIds": ["brainstem-1.0.0-stable", "policy-flat-1.2.0-stable-s90"],
                "minAppVersion": "0.0.9",
                "requires": "brainstem=0.0.7",
                "changelog": "整机含平地策略",
            },
        )
        self.assertEqual(st_bnd, 201)
        self.assertEqual(bnd_res["minAppVersion"], "0.0.9")
        self.assertEqual(bnd_res["requires"], {"brainstem": "0.0.7"})
        self.assertEqual(bnd_res["changelog"], "整机含平地策略")
        self.assertIn("policy-flat-1.2.0-stable-s90", bnd_res["sourceReleaseIds"])


if __name__ == "__main__":
    unittest.main()
