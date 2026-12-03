import base64
import contextlib
import hashlib
import importlib.util
import io
import json
import os
import tarfile
import tempfile
import threading
import unittest
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import (
    Encoding,
    NoEncryption,
    PrivateFormat,
    PublicFormat,
)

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
        elif self.path == "/ota/v1/releases/bundle":
            self._send_json(
                201,
                {
                    "releaseId": body["releaseId"],
                    "version": body["version"],
                    "sequence": body["sequence"],
                    "artifactType": "release_bundle",
                    "bundleItems": [{"component": cid} for cid in body.get("sourceReleaseIds", [])],
                },
            )
        elif (
            self.path.startswith("/ota/v1/releases/")
            and self.path.rsplit("/", 1)[-1] in ("pause", "resume", "revoke")
        ):
            parts = self.path.split("/")
            rel_id = parts[4]
            act = parts[5]
            status_map = {"pause": "paused", "resume": "active", "revoke": "revoked"}
            self._send_json(
                200,
                {
                    "releaseId": rel_id,
                    "status": status_map[act],
                    "statusReason": (body or {}).get("reason"),
                    "affectedRollouts": [],
                    "cancelledJobs": [],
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


class MockGithubHandler(BaseHTTPRequestHandler):
    releases: dict[tuple[str, str], dict] = {}
    asset_bytes: dict[tuple[str, str, str], bytes] = {}
    requests_log: list[tuple[str, str, dict | None]] = []
    next_release_id: int = 100
    next_asset_id: int = 500
    base_url: str = ""

    @classmethod
    def reset(cls, base_url: str = "") -> None:
        cls.releases = {}
        cls.asset_bytes = {}
        cls.requests_log = []
        cls.next_release_id = 100
        cls.next_asset_id = 500
        cls.base_url = base_url.rstrip("/")

    def log_message(self, format: str, *args) -> None:  # noqa: A002
        return

    def _read_body(self) -> bytes:
        length = int(self.headers.get("Content-Length", "0"))
        return self.rfile.read(length) if length > 0 else b""

    def _send_json(self, status: int, body: dict | list | None) -> None:
        payload = b"" if body is None else json.dumps(body).encode("utf-8")
        self.send_response(status)
        if body is not None:
            self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        if payload:
            self.wfile.write(payload)

    def _find_by_id(self, owner: str, repo: str, rel_id: int) -> tuple[tuple[str, str], dict] | None:
        repo_full = f"{owner}/{repo}"
        for key, rel in self.releases.items():
            if key[0] == repo_full and int(rel["id"]) == rel_id:
                return key, rel
        return None

    def do_GET(self) -> None:  # noqa: N802
        parsed = urllib.parse.urlparse(self.path)
        parts = [p for p in parsed.path.split("/") if p]
        self.requests_log.append(("GET", self.path, None))
        if len(parts) == 6 and parts[0] == "repos" and parts[3] == "releases" and parts[4] == "tags":
            repo_full = f"{parts[1]}/{parts[2]}"
            tag = urllib.parse.unquote(parts[5])
            rel = self.releases.get((repo_full, tag))
            if rel is None:
                self._send_json(404, {"message": "Not Found"})
            else:
                self._send_json(200, rel)
            return
        self._send_json(404, {"message": "Not Found"})

    def do_POST(self) -> None:  # noqa: N802
        parsed = urllib.parse.urlparse(self.path)
        parts = [p for p in parsed.path.split("/") if p]
        raw = self._read_body()
        if len(parts) == 5 and parts[0] == "repos" and parts[3] == "releases" and parts[4] == "assets":
            self._send_json(404, {"message": "Unexpected upload path"})
            return
        if len(parts) == 6 and parts[0] == "uploads" and parts[1] == "repos" and parts[4] == "releases" and parts[5].isdigit():
            # Not used here; assets path is 7 segments.
            self._send_json(404, {"message": "Not Found"})
            return
        if len(parts) == 7 and parts[0] == "uploads" and parts[1] == "repos" and parts[4] == "releases" and parts[6] == "assets":
            owner, repo, rel_id = parts[2], parts[3], int(parts[5])
            qs = urllib.parse.parse_qs(parsed.query)
            asset_name = (qs.get("name") or [""])[0]
            self.requests_log.append(("POST", self.path, {"name": asset_name, "size": len(raw)}))
            found = self._find_by_id(owner, repo, rel_id)
            if not found:
                self._send_json(404, {"message": "Release Not Found"})
                return
            _, rel = found
            MockGithubHandler.next_asset_id += 1
            aid = MockGithubHandler.next_asset_id
            sha = hashlib.sha256(raw).hexdigest()
            asset = {
                "id": aid,
                "name": asset_name,
                "size": len(raw),
                "digest": f"sha256:{sha}",
                "content_type": self.headers.get("Content-Type", "application/octet-stream"),
                "browser_download_url": f"https://github.com/{owner}/{repo}/releases/download/{rel['tag_name']}/{asset_name}",
            }
            rel["assets"].append(asset)
            MockGithubHandler.asset_bytes[(f"{owner}/{repo}", rel["tag_name"], asset_name)] = raw
            self._send_json(201, asset)
            return
        body = json.loads(raw.decode("utf-8")) if raw else {}
        self.requests_log.append(("POST", self.path, body))
        if len(parts) == 4 and parts[0] == "repos" and parts[3] == "releases":
            owner, repo = parts[1], parts[2]
            repo_full = f"{owner}/{repo}"
            tag = body["tag_name"]
            MockGithubHandler.next_release_id += 1
            rel_id = MockGithubHandler.next_release_id
            rel_obj = {
                "id": rel_id,
                "tag_name": tag,
                "name": body.get("name", tag),
                "body": body.get("body", ""),
                "draft": bool(body.get("draft", False)),
                "prerelease": bool(body.get("prerelease", False)),
                "target_commitish": body.get("target_commitish", ""),
                "html_url": f"https://github.com/{repo_full}/releases/tag/{tag}",
                "upload_url": f"{self.base_url}/uploads/repos/{repo_full}/releases/{rel_id}/assets{{?name,label}}",
                "assets": [],
            }
            self.releases[(repo_full, tag)] = rel_obj
            self._send_json(201, {k: v for k, v in rel_obj.items() if not k.startswith("_")})
            return
        self._send_json(404, {"message": "Not Found"})

    def do_PATCH(self) -> None:  # noqa: N802
        parsed = urllib.parse.urlparse(self.path)
        parts = [p for p in parsed.path.split("/") if p]
        body = json.loads(self._read_body().decode("utf-8"))
        self.requests_log.append(("PATCH", self.path, body))
        if len(parts) == 5 and parts[0] == "repos" and parts[3] == "releases" and parts[4].isdigit():
            owner, repo, rel_id = parts[1], parts[2], int(parts[4])
            found = self._find_by_id(owner, repo, rel_id)
            if not found:
                self._send_json(404, {"message": "Not Found"})
                return
            _, rel = found
            for k in ("name", "body", "prerelease"):
                if k in body:
                    rel[k] = body[k]
            self._send_json(200, {k: v for k, v in rel.items() if not k.startswith("_")})
            return
        self._send_json(404, {"message": "Not Found"})

    def do_DELETE(self) -> None:  # noqa: N802
        parsed = urllib.parse.urlparse(self.path)
        parts = [p for p in parsed.path.split("/") if p]
        self.requests_log.append(("DELETE", self.path, None))
        if len(parts) == 6 and parts[0] == "repos" and parts[3] == "releases" and parts[4] == "assets" and parts[5].isdigit():
            repo_full = f"{parts[1]}/{parts[2]}"
            aid = int(parts[5])
            for (rf, _), rel in self.releases.items():
                if rf == repo_full:
                    before = len(rel["assets"])
                    rel["assets"] = [a for a in rel["assets"] if int(a["id"]) != aid]
                    if len(rel["assets"]) != before:
                        self._send_json(204, None)
                        return
        self._send_json(404, {"message": "Not Found"})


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

        old_env = {
            k: os.environ.get(k)
            for k in (
                "DOSO_OSS_ACCESS_KEY_ID",
                "DOSO_OSS_ACCESS_KEY_SECRET",
                "DOSO_RELEASE_API_TOKEN",
                "DOSO_GITHUB_TOKEN",
                "DOSO_GITHUB_API_BASE",
                "DOSO_GITHUB_UPLOAD_BASE",
            )
        }
        os.environ["DOSO_OSS_ACCESS_KEY_ID"] = "ak-test"
        os.environ["DOSO_OSS_ACCESS_KEY_SECRET"] = "sk-test"
        os.environ["DOSO_RELEASE_API_TOKEN"] = "tok-publish-123"
        os.environ["DOSO_GITHUB_TOKEN"] = "gh-tok-test"
        ops.oss_request = fake_oss_request

        MockReleaseHandler.requests_log = []
        MockReleaseHandler.job_phases = ["downloading", "waiting_safe_window", "succeeded"]
        MockReleaseHandler.android_latest = None
        server = ThreadingHTTPServer(("127.0.0.1", 0), MockReleaseHandler)
        gh_server = ThreadingHTTPServer(("127.0.0.1", 0), MockGithubHandler)
        gh_base = f"http://127.0.0.1:{gh_server.server_address[1]}"
        MockGithubHandler.reset(gh_base)
        os.environ["DOSO_GITHUB_API_BASE"] = gh_base
        os.environ["DOSO_GITHUB_UPLOAD_BASE"] = f"{gh_base}/uploads"
        t = threading.Thread(target=server.serve_forever, daemon=True)
        gh_t = threading.Thread(target=gh_server.serve_forever, daemon=True)
        t.start()
        gh_t.start()
        try:
            base = f"http://127.0.0.1:{server.server_address[1]}/ota"

            # 1. Dry-run robot publish writes template and touches neither OSS, SWAS API, nor GitHub.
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
            self.assertEqual(MockGithubHandler.requests_log, [])

            # 2. Live one-click robot publish + GitHub Release sync + single-device dispatch + --watch until succeeded.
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
            bs_gh = MockGithubHandler.releases.get(("Kitjesen/brainstem", "v0.0.4"))
            self.assertIsNotNone(bs_gh)
            self.assertTrue(bs_gh["prerelease"])
            self.assertEqual(bs_gh["assets"][0]["name"], "doso-brainstem-v0.0.4-linux-arm64.tar.gz")

            # 3. Standalone register-release & list all releases.
            self.assertEqual(ops.main(["--base-url", base, "register-release", "--template", str(saved_tpl)]), 0)
            self.assertEqual(ops.main(["--base-url", base, "releases"]), 0)

            # 4. One-click Android publish (OSS upload + POST /v1/apps/android/releases + public /latest verify + GitHub Release).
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
            app_gh = MockGithubHandler.releases.get(("Kitjesen/doso-app", "v0.0.2-code57"))
            self.assertIsNotNone(app_gh)
            self.assertFalse(app_gh["prerelease"])
            apk_sha = hashlib.sha256(apk_file.read_bytes()).hexdigest()[:8]
            self.assertEqual(app_gh["assets"][0]["name"], f"DOSO-0.0.2-code57-{apk_sha}.apk")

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
            gh_server.shutdown()
            gh_server.server_close()
            ops.oss_request = orig_oss_request
            for k, old in old_env.items():
                if old is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = old

    def test_github_release_sync_conventions_idempotency_overwrite_and_skip(self) -> None:
        apk_v1 = self.root / "app-qa-v1.apk"
        apk_v1.write_bytes(b"PK\x03\x04qa-apk-bytes-v1")
        apk_v2 = self.root / "app-qa-v2.apk"
        apk_v2.write_bytes(b"PK\x03\x04qa-apk-bytes-v2-modified")
        ota_src = self.root / "ota_src"
        ota_src.mkdir()
        (ota_src / "doso-ota").write_bytes(b"\x7fELFota-bin")
        voice_src = self.root / "voice_src"
        voice_src.mkdir()
        (voice_src / "voice.bin").write_bytes(b"voice-bin")

        orig_oss_request = ops.oss_request
        ops.oss_request = lambda *args, **kwargs: (404, {}, b"") if args[0] == "HEAD" else (200, {"etag": '"e"'}, b"")

        env_keys = (
            "DOSO_OSS_ACCESS_KEY_ID",
            "DOSO_OSS_ACCESS_KEY_SECRET",
            "DOSO_RELEASE_API_TOKEN",
            "DOSO_GITHUB_TOKEN",
            "DOSO_GITHUB_API_BASE",
            "DOSO_GITHUB_UPLOAD_BASE",
        )
        old_env = {k: os.environ.get(k) for k in env_keys}
        MockReleaseHandler.requests_log = []
        MockReleaseHandler.android_latest = None
        api_server = ThreadingHTTPServer(("127.0.0.1", 0), MockReleaseHandler)
        gh_server = ThreadingHTTPServer(("127.0.0.1", 0), MockGithubHandler)
        gh_base = f"http://127.0.0.1:{gh_server.server_address[1]}"
        MockGithubHandler.reset(gh_base)
        os.environ["DOSO_OSS_ACCESS_KEY_ID"] = "ak-test"
        os.environ["DOSO_OSS_ACCESS_KEY_SECRET"] = "sk-test"
        os.environ["DOSO_RELEASE_API_TOKEN"] = "tok-test"
        os.environ["DOSO_GITHUB_TOKEN"] = "gh-tok-test"
        os.environ["DOSO_GITHUB_API_BASE"] = gh_base
        os.environ["DOSO_GITHUB_UPLOAD_BASE"] = f"{gh_base}/uploads"

        t1 = threading.Thread(target=api_server.serve_forever, daemon=True)
        t2 = threading.Thread(target=gh_server.serve_forever, daemon=True)
        t1.start()
        t2.start()
        try:
            base = f"http://127.0.0.1:{api_server.server_address[1]}/ota"

            # 1. QA Android dry-run previews expected GitHub Release without network calls.
            buf_dry = io.StringIO()
            with contextlib.redirect_stdout(buf_dry):
                rc_dry = ops.main(
                    [
                        "--base-url",
                        base,
                        "publish-android",
                        "--apk",
                        str(apk_v1),
                        "--channel",
                        "qa",
                        "--version-name",
                        "0.0.15-qa",
                        "--version-code",
                        "15",
                        "--dry-run",
                    ]
                )
            self.assertEqual(rc_dry, 0)
            dry_json = json.loads(buf_dry.getvalue())
            sha1_prefix = hashlib.sha256(apk_v1.read_bytes()).hexdigest()[:8]
            self.assertEqual(dry_json["githubRelease"]["repo"], "Kitjesen/doso-app")
            self.assertEqual(dry_json["githubRelease"]["tagName"], "v0.0.15-qa-code15")
            self.assertEqual(dry_json["githubRelease"]["title"], "DOSO 0.0.15-qa code15")
            self.assertEqual(dry_json["githubRelease"]["assetName"], f"DOSO-0.0.15-qa-code15-{sha1_prefix}.apk")
            self.assertTrue(dry_json["githubRelease"]["prerelease"])
            self.assertEqual(MockGithubHandler.requests_log, [])

            # 2. Live QA Android publish creates prerelease + streams APK asset.
            buf_live = io.StringIO()
            with contextlib.redirect_stdout(buf_live):
                rc_live = ops.main(
                    [
                        "--base-url",
                        base,
                        "publish-android",
                        "--apk",
                        str(apk_v1),
                        "--channel",
                        "qa",
                        "--version-name",
                        "0.0.15-qa",
                        "--version-code",
                        "15",
                        "--changelog",
                        "电池与配网更新",
                    ]
                )
            self.assertEqual(rc_live, 0)
            live_json = json.loads(buf_live.getvalue())
            self.assertEqual(live_json["githubRelease"]["action"], "created")
            self.assertEqual(live_json["githubRelease"]["assetAction"], "uploaded")
            rel = MockGithubHandler.releases[("Kitjesen/doso-app", "v0.0.15-qa-code15")]
            self.assertEqual(
                MockGithubHandler.asset_bytes[
                    ("Kitjesen/doso-app", "v0.0.15-qa-code15", f"DOSO-0.0.15-qa-code15-{sha1_prefix}.apk")
                ],
                apk_v1.read_bytes(),
            )

            # 3. Re-publishing identical APK patches metadata & reuses existing asset without duplicate upload.
            uploads_before = sum(1 for m, p, _ in MockGithubHandler.requests_log if m == "POST" and "/uploads/" in p)
            buf_idem = io.StringIO()
            with contextlib.redirect_stdout(buf_idem):
                rc_idem = ops.main(
                    [
                        "--base-url",
                        base,
                        "publish-android",
                        "--apk",
                        str(apk_v1),
                        "--channel",
                        "qa",
                        "--version-name",
                        "0.0.15-qa",
                        "--version-code",
                        "15",
                        "--skip-upload",
                        "--changelog",
                        "补充说明",
                    ]
                )
            self.assertEqual(rc_idem, 0)
            idem_json = json.loads(buf_idem.getvalue())
            self.assertEqual(idem_json["githubRelease"]["action"], "updated")
            self.assertEqual(idem_json["githubRelease"]["assetAction"], "reused")
            uploads_after = sum(1 for m, p, _ in MockGithubHandler.requests_log if m == "POST" and "/uploads/" in p)
            self.assertEqual(uploads_after, uploads_before)

            # 4. Conflicting asset bytes on same filename & tag fail without --overwrite, and replace cleanly with --overwrite.
            old_asset_id = rel["assets"][0]["id"]
            with self.assertRaises(ops.OpsError):
                ops.sync_github_release(
                    repo="Kitjesen/doso-app",
                    tag_name="v0.0.15-qa-code15",
                    title="DOSO 0.0.15-qa code15",
                    body="conflict",
                    asset_path=apk_v2,
                    asset_name=f"DOSO-0.0.15-qa-code15-{sha1_prefix}.apk",
                    content_type="application/vnd.android.package-archive",
                    prerelease=True,
                    overwrite=False,
                )

            replaced = ops.sync_github_release(
                repo="Kitjesen/doso-app",
                tag_name="v0.0.15-qa-code15",
                title="DOSO 0.0.15-qa code15",
                body="replaced",
                asset_path=apk_v2,
                asset_name=f"DOSO-0.0.15-qa-code15-{sha1_prefix}.apk",
                content_type="application/vnd.android.package-archive",
                prerelease=True,
                overwrite=True,
            )
            self.assertEqual(replaced["assetAction"], "replaced")
            self.assertIn(
                ("DELETE", f"/repos/Kitjesen/doso-app/releases/assets/{old_asset_id}"),
                [(m, p) for m, p, _ in MockGithubHandler.requests_log],
            )
            self.assertEqual(
                MockGithubHandler.asset_bytes[
                    ("Kitjesen/doso-app", "v0.0.15-qa-code15", f"DOSO-0.0.15-qa-code15-{sha1_prefix}.apk")
                ],
                apk_v2.read_bytes(),
            )

            # 5. --skip-github-release suppresses GitHub requests completely.
            reqs_before_skip = len(MockGithubHandler.requests_log)
            buf_skip = io.StringIO()
            with contextlib.redirect_stdout(buf_skip):
                rc_skip = ops.main(
                    [
                        "--base-url",
                        base,
                        "publish-android",
                        "--apk",
                        str(apk_v1),
                        "--channel",
                        "qa",
                        "--version-name",
                        "0.0.16-qa",
                        "--version-code",
                        "16",
                        "--skip-github-release",
                    ]
                )
            self.assertEqual(rc_skip, 0)
            self.assertTrue(json.loads(buf_skip.getvalue())["githubRelease"]["skipped"])
            self.assertEqual(len(MockGithubHandler.requests_log), reqs_before_skip)

            # 6. Robot component default repo routing: ota -> Kitjesen/robot-cloud, voice -> Kitjesen/doso-voice.
            self.assertEqual(
                ops.main(
                    [
                        "--base-url",
                        base,
                        "publish",
                        "--type",
                        "component_release",
                        "--component",
                        "ota",
                        "--source-dir",
                        str(ota_src),
                        "--release-id",
                        "ota-v0.1.5",
                        "--version",
                        "0.1.5",
                        "--sequence",
                        "219",
                        "--channel",
                        "qa",
                    ]
                ),
                0,
            )
            self.assertIn(("Kitjesen/robot-cloud", "ota-v0.1.5"), MockGithubHandler.releases)

            self.assertEqual(
                ops.main(
                    [
                        "--base-url",
                        base,
                        "publish",
                        "--type",
                        "component_release",
                        "--component",
                        "voice",
                        "--source-dir",
                        str(voice_src),
                        "--release-id",
                        "voice-v0.1.3",
                        "--version",
                        "0.1.3",
                        "--sequence",
                        "220",
                        "--channel",
                        "stable",
                    ]
                ),
                0,
            )
            voice_rel = MockGithubHandler.releases[("Kitjesen/doso-voice", "voice-v0.1.3")]
            self.assertFalse(voice_rel["prerelease"])
        finally:
            api_server.shutdown()
            api_server.server_close()
            gh_server.shutdown()
            gh_server.server_close()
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

    def test_sign_manifest_and_verify_roundtrip_for_bare_and_template(self) -> None:
        priv = Ed25519PrivateKey.generate()
        priv_pem = priv.private_bytes(Encoding.PEM, PrivateFormat.PKCS8, NoEncryption())
        pub_pem = priv.public_key().public_bytes(Encoding.PEM, PublicFormat.SubjectPublicKeyInfo)
        priv_path = self.root / "priv.pem"
        pub_path = self.root / "pub.pem"
        priv_path.write_bytes(priv_pem)
        pub_path.write_bytes(pub_pem)

        artifact = self.root / "bs.tar.gz"
        artifact.write_bytes(b"brainstem-tarball")
        parser = ops.build_parser()
        tpl_args = parser.parse_args(
            [
                "render-template",
                "--release-id",
                "bs-v0.1.0",
                "--version",
                "0.1.0",
                "--sequence",
                "12",
                "--channel",
                "stable",
                "--type",
                "brainstem_release",
                "--object-key",
                "firmware/stable/bs-v0.1.0/brainstem.tar.gz",
                "--artifact",
                str(artifact),
            ]
        )
        tpl = ops.render_template(tpl_args)
        tpl_path = self.root / "manifest.template.json"
        tpl_path.write_text(json.dumps(tpl), encoding="utf-8")

        env_out = self.root / "signed-envelope.json"
        rc = ops.main(
            [
                "sign-manifest",
                "--manifest",
                str(tpl_path),
                "--private-key",
                str(priv_path),
                "--ttl-seconds",
                "900",
                "--key-id",
                "key-prod-2026",
                "--hardware-revision",
                "rdk-s100p",
                "--artifact-url",
                "https://api.dosorobotics.com/ota/v1/public/firmware/download?release_id=bs-v0.1.0",
                "--output",
                str(env_out),
            ]
        )
        self.assertEqual(rc, 0)
        decoded = ops.verify_manifest_envelope(env_out, pub_path)
        self.assertEqual(decoded["releaseId"], "bs-v0.1.0")
        self.assertEqual(decoded["keyId"], "key-prod-2026")
        self.assertEqual(decoded["hardwareRevision"], "rdk-s100p")
        self.assertEqual(
            decoded["artifactUrl"],
            "https://api.dosorobotics.com/ota/v1/public/firmware/download?release_id=bs-v0.1.0",
        )
        self.assertGreater(decoded["expiresAtMs"], decoded["issuedAtMs"])

        # Also works when given a bare Manifest JSON directly (not wrapped in template).
        bare_path = self.root / "bare-manifest.json"
        bare_path.write_text(json.dumps(tpl["manifest"]), encoding="utf-8")
        bare_env = ops.sign_manifest_envelope(bare_path, priv_path, ttl_seconds=600)
        bare_env_path = self.root / "bare-env.json"
        bare_env_path.write_text(json.dumps(bare_env), encoding="utf-8")
        self.assertEqual(ops.verify_manifest_envelope(bare_env_path, pub_path)["releaseId"], "bs-v0.1.0")

        # Tampering fails verification.
        tampered = json.loads(env_out.read_text(encoding="utf-8"))
        tampered_payload = json.loads(ops.b64url_decode_nopad(tampered["payload"]).decode("utf-8"))
        tampered_payload["sequence"] = 999
        tampered["payload"] = ops.b64url_encode_nopad(
            json.dumps(tampered_payload, separators=(",", ":")).encode("utf-8")
        )
        tampered_path = self.root / "tampered-env.json"
        tampered_path.write_text(json.dumps(tampered), encoding="utf-8")
        with self.assertRaises(ops.OpsError):
            ops.verify_manifest_envelope(tampered_path, pub_path)

    def test_release_kill_switch_bundle_create_and_channel_rollout_allowlist(self) -> None:
        # Channel-aware stage layouts enforce dev->dev, qa->canary, stable->canary+prod.
        self.assertEqual([s["ring"] for s in ops.default_rollout_stages("dev")], ["dev"])
        self.assertEqual([s["ring"] for s in ops.default_rollout_stages("qa")], ["canary"])
        self.assertEqual(
            [s["ring"] for s in ops.default_rollout_stages("stable")],
            ["canary", "prod", "prod"],
        )

        old_tok = os.environ.get("DOSO_RELEASE_API_TOKEN")
        os.environ["DOSO_RELEASE_API_TOKEN"] = "tok-kill-switch"
        MockReleaseHandler.requests_log = []
        server = ThreadingHTTPServer(("127.0.0.1", 0), MockReleaseHandler)
        t = threading.Thread(target=server.serve_forever, daemon=True)
        t.start()
        try:
            base = f"http://127.0.0.1:{server.server_address[1]}/ota"
            self.assertEqual(
                ops.main(
                    ["--base-url", base, "release", "pause", "bs-v0.1.0", "--reason", "canary_check"]
                ),
                0,
            )
            self.assertEqual(
                ops.main(["--base-url", base, "release", "resume", "bs-v0.1.0"]),
                0,
            )
            self.assertEqual(
                ops.main(
                    ["--base-url", base, "release", "revoke", "bs-v0.1.0", "--reason", "critical_bug"]
                ),
                0,
            )
            self.assertEqual(
                ops.main(
                    [
                        "--base-url",
                        base,
                        "bundle",
                        "create",
                        "--release-id",
                        "motion-bundle-0.1.0",
                        "--version",
                        "0.1.0",
                        "--sequence",
                        "225",
                        "--channel",
                        "stable",
                        "--source-release-id",
                        "bs-v0.1.0",
                        "--source-release-id",
                        "pol-stand-v1",
                        "--min-app-version",
                        "0.0.2",
                        "--changelog",
                        "motion bundle",
                    ]
                ),
                0,
            )
            self.assertEqual(
                ops.main(
                    [
                        "--base-url",
                        base,
                        "rollout",
                        "create",
                        "--rollout-id",
                        "ro-qa-1",
                        "--release-id",
                        "bs-v0.1.0-qa",
                        "--channel",
                        "qa",
                        "--allow-device",
                        "dog-canary-1",
                        "--allow-device",
                        "dog-canary-2",
                    ]
                ),
                0,
            )
        finally:
            server.shutdown()
            server.server_close()
            if old_tok is None:
                os.environ.pop("DOSO_RELEASE_API_TOKEN", None)
            else:
                os.environ["DOSO_RELEASE_API_TOKEN"] = old_tok

        by_path = {(m, p): body for m, p, _, body in MockReleaseHandler.requests_log}
        self.assertEqual(by_path[("POST", "/ota/v1/releases/bs-v0.1.0/pause")], {"reason": "canary_check"})
        self.assertIn(("POST", "/ota/v1/releases/bs-v0.1.0/resume"), by_path)
        self.assertEqual(by_path[("POST", "/ota/v1/releases/bs-v0.1.0/revoke")], {"reason": "critical_bug"})

        bundle_body = by_path[("POST", "/ota/v1/releases/bundle")]
        self.assertEqual(bundle_body["releaseId"], "motion-bundle-0.1.0")
        self.assertEqual(bundle_body["sourceReleaseIds"], ["bs-v0.1.0", "pol-stand-v1"])
        self.assertEqual(bundle_body["minAppVersion"], "0.0.2")

        rollout_body = by_path[("POST", "/ota/v1/rollouts")]
        self.assertEqual(rollout_body["targetDeviceIds"], ["dog-canary-1", "dog-canary-2"])
        self.assertEqual([s["ring"] for s in rollout_body["stages"]], ["canary"])

    def test_render_robot_env_production_safety_flags(self) -> None:
        out_env = self.root / "ota.env"
        rc = ops.main(
            [
                "render-robot-env",
                "--device-id",
                "dog-prod-1",
                "--brainstem-version",
                "0.1.0",
                "--brainstem-release",
                "v0.1.0",
                "--health-verify-key",
                "/etc/doso/robot-cloud/ota/health-signing.pub.pem",
                "--lan-signed-only",
                "--require-all-motors-online",
                "--require-imu-fresh",
                "--require-can-read-only",
                "--output",
                str(out_env),
            ]
        )
        self.assertEqual(rc, 0)
        text = out_env.read_text(encoding="utf-8")
        self.assertIn("DOSO_OTA_HEALTH_VERIFY_KEY=/etc/doso/robot-cloud/ota/health-signing.pub.pem", text)
        self.assertIn("DOSO_OTA_LAN_SIGNED_ONLY=true", text)
        self.assertIn("DOSO_OTA_REQUIRE_ALL_MOTORS_ONLINE=1", text)
        self.assertIn("DOSO_OTA_REQUIRE_IMU_FRESH=1", text)
        self.assertIn("DOSO_OTA_REQUIRE_CAN_READ_ONLY=true", text)
        self.assertNotIn("\r\n", text)


if __name__ == "__main__":
    unittest.main()
