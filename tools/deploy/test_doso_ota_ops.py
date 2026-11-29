import base64
import hashlib
import importlib.util
import json
import os
import tarfile
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat

MODULE_PATH = Path(__file__).with_name("doso-ota-ops.py")
SPEC = importlib.util.spec_from_file_location("doso_ota_ops", MODULE_PATH)
assert SPEC and SPEC.loader
ops = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ops)


class MockReleaseHandler(BaseHTTPRequestHandler):
    requests_log: list[tuple[str, str, str | None, dict | None]] = []
    job_phases: list[str] = ["succeeded"]
    android_latest: dict | None = None

    def log_message(self, format: str, *args) -> None:  # noqa: A002
        return

    def _read_json(self) -> dict | None:
        length = int(self.headers.get("Content-Length", "0"))
        if length == 0:
            return None
        return json.loads(self.rfile.read(length).decode("utf-8"))

    def _send_json(self, status: int, body) -> None:
        payload = json.dumps(body).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def do_GET(self) -> None:  # noqa: N802
        auth = self.headers.get("Authorization")
        self.requests_log.append(("GET", self.path, auth, None))
        if self.path == "/ota/v1/rollouts/ro-1":
            self._send_json(200, {"rolloutId": "ro-1", "status": "active"})
        elif self.path == "/ota/v1/devices/status":
            self._send_json(200, [{"deviceId": "dev-1", "firmwareVersion": "v0.0.3"}])
        elif self.path == "/ota/v1/releases":
            self._send_json(200, [{"releaseId": "rel-pub-1", "version": "0.0.4", "sequence": 4}])
        elif self.path == "/ota/v1/devices/dev-1/firmware/jobs/job-1":
            phase = self.job_phases.pop(0) if len(self.job_phases) > 1 else self.job_phases[0]
            self._send_json(200, {"jobId": "job-1", "deviceId": "dev-1", "phase": phase, "bytesDownloaded": 128})
        elif self.path.startswith("/ota/v1/apps/android/latest?") and self.android_latest:
            self._send_json(200, self.android_latest)
        else:
            self._send_json(404, {"error": {"code": "not_found"}})

    def do_POST(self) -> None:  # noqa: N802
        auth = self.headers.get("Authorization")
        body = self._read_json()
        self.requests_log.append(("POST", self.path, auth, body))
        if self.path == "/ota/v1/releases":
            manifest = body["manifest"]
            self._send_json(
                201,
                {
                    "releaseId": manifest["releaseId"],
                    "version": manifest["version"],
                    "sequence": manifest["sequence"],
                },
            )
        elif self.path == "/ota/v1/apps/android/releases":
            MockReleaseHandler.android_latest = {
                "channel": body["channel"],
                "versionName": body["versionName"],
                "versionCode": body["versionCode"],
                "minSupportedCode": body.get("minSupportedCode", 0),
                "mandatory": body.get("mandatory", False),
                "updateAvailable": True,
                "forceUpdate": False,
                "changelog": body.get("changelog", ""),
                "apkSha256": body["apkSha256"],
                "apkSizeBytes": body["apkSizeBytes"],
                "downloadUrl": "https://oss.example/signed.apk",
                "publishedAtMs": 1700000000000,
            }
            self._send_json(200, body)
        elif self.path == "/ota/v1/rollouts":
            self._send_json(201, {"rolloutId": "ro-1", "status": "active", "releaseId": body["releaseId"]})
        elif self.path in (
            "/ota/v1/rollouts/ro-1/promote",
            "/ota/v1/rollouts/ro-1/pause",
            "/ota/v1/rollouts/ro-1/abort",
        ):
            self._send_json(200, {"rolloutId": "ro-1", "action": self.path.rsplit("/", 1)[-1]})
        elif self.path == "/ota/v1/devices/dev-1/firmware/jobs":
            self._send_json(202, {"jobId": "job-1", "releaseId": body["releaseId"], "phase": "scheduled"})
        else:
            self._send_json(404, {"error": {"code": "not_found"}})


class DosoOtaOpsTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)

    def tearDown(self) -> None:
        self.temp.cleanup()

    def test_package_brainstem_and_policy_generate_valid_sha256sums_and_modes(self) -> None:
        bs_src = self.root / "bs_src"
        (bs_src / "bin").mkdir(parents=True)
        (bs_src / "lib").mkdir(parents=True)
        (bs_src / "bin" / "doso-brainstem").write_bytes(b"\x7fELFbrainstem")
        (bs_src / "lib" / "libdoso_sdk_ffi.so").write_bytes(b"\x7fELFso")
        bs_tar = self.root / "brainstem.tar.gz"

        meta = ops.build_package(bs_src, bs_tar, "brainstem_release")
        self.assertEqual(meta["fileCount"], 3)
        self.assertEqual(meta["sizeBytes"], bs_tar.stat().st_size)

        with tarfile.open(bs_tar, "r:gz") as tf:
            names = tf.getnames()
            self.assertIn("bin/doso-brainstem", names)
            self.assertIn("SHA256SUMS", names)
            self.assertEqual(tf.getmember("bin/doso-brainstem").mode & 0o777, 0o755)
            sums = tf.extractfile("SHA256SUMS").read().decode("utf-8")
            self.assertIn("bin/doso-brainstem", sums)
            self.assertNotIn("\r\n", sums)

        pol_src = self.root / "pol_src"
        pol_src.mkdir()
        (pol_src / "policy.yaml").write_text('schema_version: 2\nmodel:\n  file: "flat.onnx"\n', encoding="utf-8")
        (pol_src / "flat.onnx").write_bytes(b"onnx-bytes")
        pol_tar = self.root / "policy.tar.gz"
        pol_meta = ops.build_package(pol_src, pol_tar, "policy_package")
        self.assertEqual(pol_meta["artifactType"], "policy_package")

    def test_package_rejects_missing_entrypoint_and_invalid_component(self) -> None:
        empty_bin = self.root / "bad_bs"
        (empty_bin / "bin").mkdir(parents=True)
        (empty_bin / "bin" / "other").write_bytes(b"x")
        with self.assertRaises(ops.OpsError):
            ops.build_package(empty_bin, self.root / "bad.tar.gz", "brainstem_release")
        with self.assertRaises(ops.OpsError):
            ops.build_package(empty_bin, self.root / "bad2.tar.gz", "component_release", component="BadComp")

    def test_render_template_and_provision_device_roundtrip(self) -> None:
        artifact = self.root / "artifact.tar.gz"
        artifact.write_bytes(b"tarball-payload")
        parser = ops.build_parser()
        args = parser.parse_args(
            [
                "render-template",
                "--release-id",
                "bs-v0.0.4",
                "--version",
                "0.0.4",
                "--sequence",
                "4",
                "--channel",
                "qa",
                "--type",
                "brainstem_release",
                "--object-key",
                "firmware/qa/bs-v0.0.4/brainstem.tar.gz",
                "--artifact",
                str(artifact),
            ]
        )
        tpl = ops.render_template(args)
        self.assertEqual(tpl["objectKey"], "firmware/qa/bs-v0.0.4/brainstem.tar.gz")
        self.assertEqual(tpl["manifest"]["artifactSizeBytes"], len(b"tarball-payload"))
        self.assertEqual(
            tpl["manifest"]["artifactSha256"],
            hashlib.sha256(b"tarball-payload").hexdigest(),
        )

        devices_file = self.root / "devices.json"
        ops.provision_device(
            devices_file=devices_file,
            device_id="13131313-1313-4131-8131-131313131313",
            model="THUNDER 01",
            hardware_revision="rdk-s100p",
            ring="canary",
            tags=["dog3", "rdk-s100p", "dog3"],
            enabled=True,
            dry_run=False,
        )
        saved = json.loads(devices_file.read_text(encoding="utf-8"))
        self.assertEqual(saved["13131313-1313-4131-8131-131313131313"]["ring"], "canary")
        self.assertEqual(saved["13131313-1313-4131-8131-131313131313"]["tags"], ["dog3", "rdk-s100p"])

        # ReleaseBundle template with bundleObjectKeys (empty top-level objectKey).
        cl_art = self.root / "cl.tar.gz"
        cl_art.write_bytes(b"cl-payload")
        bundle_spec = self.root / "bundle.json"
        bundle_spec.write_text(
            json.dumps(
                [
                    {
                        "component": "brainstem",
                        "version": "0.0.4",
                        "objectKey": "firmware/qa/b1/brainstem.tar.gz",
                        "artifact": str(artifact),
                    },
                    {
                        "component": "cloud-link",
                        "version": "0.2.0",
                        "objectKey": "firmware/qa/b1/cloud-link.tar.gz",
                        "artifact": str(cl_art),
                        "requires": {"brainstem": "0.0.4"},
                    },
                ]
            ),
            encoding="utf-8",
        )
        b_args = parser.parse_args(
            [
                "render-template",
                "--release-id",
                "bundle-0.0.4",
                "--version",
                "0.0.4",
                "--sequence",
                "5",
                "--channel",
                "qa",
                "--type",
                "release_bundle",
                "--bundle-spec",
                str(bundle_spec),
            ]
        )
        b_tpl = ops.render_template(b_args)
        self.assertEqual(b_tpl["objectKey"], "")
        self.assertEqual(
            b_tpl["bundleObjectKeys"],
            {
                "brainstem": "firmware/qa/b1/brainstem.tar.gz",
                "cloud-link": "firmware/qa/b1/cloud-link.tar.gz",
            },
        )
        self.assertEqual(len(b_tpl["manifest"]["bundleItems"]), 2)

    def test_verify_manifest_ed25519_and_rejects_tamper(self) -> None:
        priv = Ed25519PrivateKey.generate()
        pub_pem = priv.public_key().public_bytes(Encoding.PEM, PublicFormat.SubjectPublicKeyInfo)
        pub_path = self.root / "pub.pem"
        pub_path.write_bytes(pub_pem)

        payload = json.dumps({"releaseId": "r1", "version": "0.0.4"}).encode("utf-8")
        sig = priv.sign(payload)
        env_path = self.root / "env.json"
        env_path.write_text(
            json.dumps(
                {
                    "payload": base64.urlsafe_b64encode(payload).rstrip(b"=").decode("ascii"),
                    "signature": base64.urlsafe_b64encode(sig).rstrip(b"=").decode("ascii"),
                }
            ),
            encoding="utf-8",
        )
        decoded = ops.verify_manifest_envelope(env_path, pub_path)
        self.assertEqual(decoded["releaseId"], "r1")

        bad_env = self.root / "bad_env.json"
        bad_env.write_text(
            json.dumps(
                {
                    "payload": base64.urlsafe_b64encode(b'{"releaseId":"tampered"}').rstrip(b"=").decode("ascii"),
                    "signature": base64.urlsafe_b64encode(sig).rstrip(b"=").decode("ascii"),
                }
            ),
            encoding="utf-8",
        )
        with self.assertRaises(ops.OpsError):
            ops.verify_manifest_envelope(bad_env, pub_path)

    def test_oss_upload_dry_run_hides_secret_and_rollout_http_commands(self) -> None:
        artifact = self.root / "up.tar.gz"
        artifact.write_bytes(b"oss-bytes")
        old_ak = os.environ.get("DOSO_OSS_ACCESS_KEY_ID")
        old_sk = os.environ.get("DOSO_OSS_ACCESS_KEY_SECRET")
        old_tok = os.environ.get("DOSO_RELEASE_API_TOKEN")
        try:
            os.environ["DOSO_OSS_ACCESS_KEY_ID"] = "ak-test"
            os.environ["DOSO_OSS_ACCESS_KEY_SECRET"] = "top-secret-sk"
            os.environ["DOSO_RELEASE_API_TOKEN"] = "bearer-secret-token"
            rc = ops.main(
                [
                    "oss-upload",
                    "--file",
                    str(artifact),
                    "--object-key",
                    "firmware/qa/r1/up.tar.gz",
                    "--dry-run",
                ]
            )
            self.assertEqual(rc, 0)

            MockReleaseHandler.requests_log = []
            server = ThreadingHTTPServer(("127.0.0.1", 0), MockReleaseHandler)
            t = threading.Thread(target=server.serve_forever, daemon=True)
            t.start()
            try:
                base = f"http://127.0.0.1:{server.server_address[1]}/ota"
                self.assertEqual(
                    ops.main(["--base-url", base, "rollout", "create", "--release-id", "rel-1"]),
                    0,
                )
                self.assertEqual(ops.main(["--base-url", base, "rollout", "status", "ro-1"]), 0)
                self.assertEqual(ops.main(["--base-url", base, "rollout", "promote", "ro-1"]), 0)
                self.assertEqual(ops.main(["--base-url", base, "rollout", "abort", "ro-1"]), 0)
                self.assertEqual(ops.main(["--base-url", base, "fleet-status"]), 0)
                self.assertEqual(
                    ops.main(
                        [
                            "--base-url",
                            base,
                            "job",
                            "start",
                            "--device-id",
                            "dev-1",
                            "--release-id",
                            "rel-1",
                            "--idempotency-key",
                            "idem-1",
                        ]
                    ),
                    0,
                )
            finally:
                server.shutdown()
                server.server_close()

            paths = [(m, p, a) for m, p, a, _ in MockReleaseHandler.requests_log]
            self.assertIn(("POST", "/ota/v1/rollouts", "Bearer bearer-secret-token"), paths)
            self.assertIn(("GET", "/ota/v1/rollouts/ro-1", "Bearer bearer-secret-token"), paths)
            self.assertIn(("POST", "/ota/v1/rollouts/ro-1/promote", "Bearer bearer-secret-token"), paths)
            self.assertIn(("POST", "/ota/v1/rollouts/ro-1/abort", "Bearer bearer-secret-token"), paths)
            self.assertIn(("GET", "/ota/v1/devices/status", "Bearer bearer-secret-token"), paths)
            self.assertIn(
                ("POST", "/ota/v1/devices/dev-1/firmware/jobs", "Bearer bearer-secret-token"),
                paths,
            )
        finally:
            for k, old in (
                ("DOSO_OSS_ACCESS_KEY_ID", old_ak),
                ("DOSO_OSS_ACCESS_KEY_SECRET", old_sk),
                ("DOSO_RELEASE_API_TOKEN", old_tok),
            ):
                if old is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = old

    def test_default_ota_cloud_url_uses_formal_domain(self) -> None:
        old_url = os.environ.pop("DOSO_OTA_CLOUD_URL", None)
        try:
            parser = ops.build_parser()
            fleet_args = parser.parse_args(["fleet-status"])
            self.assertEqual(fleet_args.base_url, "https://api.dosorobotics.com/ota")
            env_args = parser.parse_args(
                [
                    "render-robot-env",
                    "--device-id",
                    "dev-1",
                    "--brainstem-version",
                    "0.0.3",
                    "--brainstem-release",
                    "v0.0.3",
                ]
            )
            self.assertEqual(env_args.cloud_url, "https://api.dosorobotics.com/ota")
        finally:
            if old_url is not None:
                os.environ["DOSO_OTA_CLOUD_URL"] = old_url

    def test_one_click_publish_robot_and_android_end_to_end(self) -> None:
        bs_src = self.root / "bs_pub"
        (bs_src / "bin").mkdir(parents=True)
        (bs_src / "bin" / "doso-brainstem").write_bytes(b"\x7fELFbrainstem-v4")
        apk_file = self.root / "doso-0.0.2.apk"
        apk_file.write_bytes(b"PK\x03\x04fake-apk-payload")
        saved_tpl = self.root / "saved-template.json"

        oss_calls: list[tuple[str, str]] = []
        orig_oss_request = ops.oss_request

        def fake_oss_request(method, bucket, endpoint, object_key, ak_id, ak_secret, body_path=None, content_type=""):
            oss_calls.append((method, object_key))
            if method == "HEAD":
                return 404, {}, b""
            if method == "PUT":
                return 200, {"etag": '"fake-etag"'}, b""
            raise AssertionError(f"unexpected OSS method {method}")

        old_env = {k: os.environ.get(k) for k in ("DOSO_OSS_ACCESS_KEY_ID", "DOSO_OSS_ACCESS_KEY_SECRET", "DOSO_RELEASE_API_TOKEN")}
        os.environ["DOSO_OSS_ACCESS_KEY_ID"] = "ak-test"
        os.environ["DOSO_OSS_ACCESS_KEY_SECRET"] = "sk-test"
        os.environ["DOSO_RELEASE_API_TOKEN"] = "tok-publish-123"
        ops.oss_request = fake_oss_request

        MockReleaseHandler.requests_log = []
        MockReleaseHandler.job_phases = ["downloading", "waiting_safe_window", "succeeded"]
        MockReleaseHandler.android_latest = None
        server = ThreadingHTTPServer(("127.0.0.1", 0), MockReleaseHandler)
        t = threading.Thread(target=server.serve_forever, daemon=True)
        t.start()
        try:
            base = f"http://127.0.0.1:{server.server_address[1]}/ota"

            # 1. Dry-run robot publish writes template and touches neither OSS nor API.
            rc_dry = ops.main(
                [
                    "--base-url",
                    base,
                    "publish",
                    "--type",
                    "brainstem_release",
                    "--source-dir",
                    str(bs_src),
                    "--release-id",
                    "bs-v0.0.4",
                    "--version",
                    "0.0.4",
                    "--sequence",
                    "4",
                    "--channel",
                    "qa",
                    "--save-template",
                    str(saved_tpl),
                    "--dry-run",
                ]
            )
            self.assertEqual(rc_dry, 0)
            self.assertTrue(saved_tpl.is_file())
            self.assertEqual(oss_calls, [])
            self.assertEqual(MockReleaseHandler.requests_log, [])

            # 2. Live one-click robot publish + single-device dispatch + --watch until succeeded.
            rc_pub = ops.main(
                [
                    "--base-url",
                    base,
                    "publish",
                    "--type",
                    "brainstem_release",
                    "--source-dir",
                    str(bs_src),
                    "--release-id",
                    "bs-v0.0.4",
                    "--version",
                    "0.0.4",
                    "--sequence",
                    "4",
                    "--channel",
                    "qa",
                    "--device-id",
                    "dev-1",
                    "--watch",
                    "--poll-interval",
                    "0.05",
                ]
            )
            self.assertEqual(rc_pub, 0)
            self.assertIn(("HEAD", "firmware/qa/bs-v0.0.4/brainstem.tar.gz"), oss_calls)
            self.assertIn(("PUT", "firmware/qa/bs-v0.0.4/brainstem.tar.gz"), oss_calls)

            # 3. Standalone register-release & list all releases.
            self.assertEqual(ops.main(["--base-url", base, "register-release", "--template", str(saved_tpl)]), 0)
            self.assertEqual(ops.main(["--base-url", base, "releases"]), 0)

            # 4. One-click Android publish (OSS upload + POST /v1/apps/android/releases + public /latest verify).
            rc_apk = ops.main(
                [
                    "--base-url",
                    base,
                    "publish-android",
                    "--apk",
                    str(apk_file),
                    "--channel",
                    "prod",
                    "--version-name",
                    "0.0.2",
                    "--version-code",
                    "57",
                    "--min-supported-code",
                    "56",
                    "--changelog",
                    "流畅版与35套动作",
                ]
            )
            self.assertEqual(rc_apk, 0)
            self.assertIn(("PUT", "apps/android/prod/0.0.2/doso-0.0.2-vc57.apk"), oss_calls)

            paths = [(m, p) for m, p, _, _ in MockReleaseHandler.requests_log]
            self.assertIn(("POST", "/ota/v1/releases"), paths)
            self.assertIn(("POST", "/ota/v1/devices/dev-1/firmware/jobs"), paths)
            self.assertIn(("GET", "/ota/v1/devices/dev-1/firmware/jobs/job-1"), paths)
            self.assertIn(("GET", "/ota/v1/releases"), paths)
            self.assertIn(("POST", "/ota/v1/apps/android/releases"), paths)
            self.assertIn(("GET", "/ota/v1/apps/android/latest?channel=prod&version_code=56"), paths)
        finally:
            server.shutdown()
            server.server_close()
            ops.oss_request = orig_oss_request
            for k, old in old_env.items():
                if old is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = old

    def test_package_and_publish_ota_component_release_contract(self) -> None:
        # 1. Both bin/doso-ota and flat doso-ota layouts package with 0755 mode and SHA256SUMS.
        bin_src = self.root / "ota_bin_src"
        (bin_src / "bin").mkdir(parents=True)
        (bin_src / "bin" / "doso-ota").write_bytes(b"\x7fELFota-bin")
        bin_tar = self.root / "ota-bin.tar.gz"
        meta_bin = ops.build_package(bin_src, bin_tar, "component_release", component="ota")
        self.assertEqual(meta_bin["component"], "ota")
        with tarfile.open(bin_tar, "r:gz") as tf:
            names = tf.getnames()
            self.assertIn("bin/doso-ota", names)
            self.assertIn("SHA256SUMS", names)
            self.assertEqual(tf.getmember("bin/doso-ota").mode & 0o777, 0o755)

        flat_src = self.root / "ota_flat_src"
        flat_src.mkdir()
        (flat_src / "doso-ota").write_bytes(b"non-elf-ota-binary")
        flat_tar = self.root / "ota-flat.tar.gz"
        ops.build_package(flat_src, flat_tar, "component_release", component="ota")
        with tarfile.open(flat_tar, "r:gz") as tf:
            self.assertIn("doso-ota", tf.getnames())
            self.assertEqual(tf.getmember("doso-ota").mode & 0o777, 0o755)

        # 2. Missing or empty doso-ota binary is rejected before upload.
        bad_src = self.root / "ota_bad_src"
        (bad_src / "bin").mkdir(parents=True)
        (bad_src / "bin" / "other").write_bytes(b"not-ota")
        with self.assertRaises(ops.OpsError):
            ops.build_package(bad_src, self.root / "ota-bad.tar.gz", "component_release", component="ota")

        empty_src = self.root / "ota_empty_src"
        (empty_src / "bin").mkdir(parents=True)
        (empty_src / "bin" / "doso-ota").write_bytes(b"")
        with self.assertRaises(ops.OpsError):
            ops.build_package(empty_src, self.root / "ota-empty.tar.gz", "component_release", component="ota")

        # 3. Template rendering defaults systemdUnit to doso-ota.service and allows explicit override.
        parser = ops.build_parser()
        tpl_args = parser.parse_args(
            [
                "render-template",
                "--release-id",
                "ota-v0.1.1",
                "--version",
                "0.1.1",
                "--sequence",
                "10",
                "--channel",
                "qa",
                "--type",
                "component_release",
                "--component",
                "ota",
                "--hardware-revision",
                "arm64-universal",
                "--object-key",
                ops.default_robot_object_key("component_release", "qa", "ota-v0.1.1", component="ota"),
                "--artifact",
                str(bin_tar),
            ]
        )
        tpl = ops.render_template(tpl_args)
        self.assertEqual(tpl["objectKey"], "components/ota/qa/ota-v0.1.1/ota.tar.gz")
        self.assertEqual(tpl["manifest"]["artifactType"], "component_release")
        self.assertEqual(tpl["manifest"]["component"], "ota")
        self.assertEqual(tpl["manifest"]["systemdUnit"], "doso-ota.service")

        override_args = parser.parse_args(
            [
                "render-template",
                "--release-id",
                "ota-v0.1.2",
                "--version",
                "0.1.2",
                "--sequence",
                "11",
                "--channel",
                "qa",
                "--type",
                "component_release",
                "--component",
                "ota",
                "--systemd-unit",
                "doso-ota-canary.service",
                "--object-key",
                "components/ota/qa/ota-v0.1.2/ota.tar.gz",
                "--artifact",
                str(bin_tar),
            ]
        )
        override_tpl = ops.render_template(override_args)
        self.assertEqual(override_tpl["manifest"]["systemdUnit"], "doso-ota-canary.service")

        # 4. Dry-run publish builds package + template with expected ota self-upgrade fields.
        saved_tpl = self.root / "ota-saved.json"
        rc_dry = ops.main(
            [
                "publish",
                "--type",
                "component_release",
                "--component",
                "ota",
                "--source-dir",
                str(bin_src),
                "--release-id",
                "ota-v0.1.1",
                "--version",
                "0.1.1",
                "--sequence",
                "10",
                "--channel",
                "qa",
                "--hardware-revision",
                "arm64-universal",
                "--save-template",
                str(saved_tpl),
                "--dry-run",
            ]
        )
        self.assertEqual(rc_dry, 0)
        saved = json.loads(saved_tpl.read_text(encoding="utf-8"))
        self.assertEqual(saved["objectKey"], "components/ota/qa/ota-v0.1.1/ota.tar.gz")
        self.assertEqual(saved["manifest"]["component"], "ota")
        self.assertEqual(saved["manifest"]["systemdUnit"], "doso-ota.service")


if __name__ == "__main__":
    unittest.main()
