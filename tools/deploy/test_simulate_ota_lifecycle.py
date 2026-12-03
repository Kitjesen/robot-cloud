#!/usr/bin/env python3
"""Unit & integration tests for tools/deploy/simulate_ota_lifecycle.py."""

from __future__ import annotations

import hashlib
import io
import json
import tarfile
import tempfile
import unittest
from pathlib import Path

import simulate_ota_lifecycle as sim


class SimulateOtaLifecycleUnitTests(unittest.TestCase):
    def test_ed25519_rfc8032_test_vector_1(self) -> None:
        # RFC 8032 Section 7.1 TEST 1
        seed = bytes.fromhex(
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60"
        )
        expected_pub = bytes.fromhex(
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        )
        self.assertEqual(sim.ed25519_public_key_from_seed(seed), expected_pub)

        priv_pem, pub_pem = sim.generate_ed25519_keypair_pem(seed)
        self.assertTrue(priv_pem.startswith("-----BEGIN PRIVATE KEY-----\n"))
        self.assertTrue(pub_pem.startswith("-----BEGIN PUBLIC KEY-----\n"))

    def test_archive_builders_include_valid_sha256sums_and_metadata(self) -> None:
        bs_tar = sim.build_brainstem_archive("1.0.0", "rel-bs-1.0.0", healthy=True)
        voice_tar = sim.build_voice_archive("1.0.0", "rel-voice-1.0.0", healthy=False)

        for blob, expected_bin in ((bs_tar, "bin/doso-brainstem"), (voice_tar, "askme/app.py")):
            with tarfile.open(fileobj=io.BytesIO(blob), mode="r:gz") as tf:
                names = tf.getnames()
                self.assertIn("SHA256SUMS", names)
                self.assertIn("release.json", names)
                self.assertIn("sim-release.json", names)
                self.assertIn(expected_bin, names)

                sums_text = tf.extractfile("SHA256SUMS").read().decode("utf-8")
                for line in sums_text.strip().splitlines():
                    digest, rel = line.split("  ", 1)
                    actual = hashlib.sha256(tf.extractfile(rel).read()).hexdigest()
                    self.assertEqual(digest, actual)

        with tarfile.open(fileobj=io.BytesIO(voice_tar), mode="r:gz") as tf:
            meta = json.loads(tf.extractfile("sim-release.json").read().decode("utf-8"))
            self.assertEqual(meta["version"], "1.0.0")
            self.assertFalse(meta["healthy"])

    def test_cross_platform_link_resolution_and_mock_server(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            v1 = root / "releases" / "1.0.0"
            v1.mkdir(parents=True)
            (v1 / "sim-release.json").write_text(
                json.dumps({"version": "1.0.0", "releaseId": "rel-1", "healthy": True}),
                encoding="utf-8",
            )
            link = root / "current"
            sim.write_initial_link(link, v1)
            self.assertEqual(sim.resolve_link_target(link), v1)

            voice_link = root / "voice-current"
            sim.write_initial_link(voice_link, v1)

            srv = sim.SimMockServer(
                bucket="sim-bucket",
                brainstem_current_link=link,
                voice_current_link=voice_link,
            )
            srv.start()
            try:
                srv.put_artifact("firmware/a.tar.gz", b"payload-bytes")
                st_h, body_h = sim.loopback_request("GET", f"{srv.base_url}/health")
                self.assertEqual(st_h, 200)
                self.assertTrue(body_h["ok"])
                self.assertEqual(body_h["version"], "1.0.0")

                st_v, body_v = sim.loopback_request("GET", f"{srv.base_url}/voice/api/status")
                self.assertEqual(st_v, 200)
                self.assertEqual(body_v["version"], "1.0.0")

                st_a, body_a = sim.loopback_request(
                    "GET",
                    f"{srv.base_url}/sim-bucket/firmware/a.tar.gz?Expires=999&Signature=abc",
                )
                self.assertEqual(st_a, 200)
                self.assertEqual(body_a, "payload-bytes")
            finally:
                srv.stop()

    def test_full_end_to_end_ota_lifecycle_with_real_binaries(self) -> None:
        report = sim.run_simulation(
            repo_root=sim.repo_root_from_script(),
            build=False,
            timeout_sec=45.0,
        )
        self.assertTrue(report["ok"])
        self.assertEqual(len(report["stages"]), 4)
        for st in report["stages"]:
            self.assertTrue(st["pass"], f"Stage failed: {st}")

        st3 = report["stages"][2]["details"]
        self.assertEqual(st3["phase"], "rolled_back")
        self.assertEqual(st3["rolledBackCurrentTarget"], "1.0.0")
        self.assertEqual(st3["rolloutStatus"], "paused_circuit_open")
        self.assertFalse(st3["secondCanaryDispatched"])

        st4 = report["stages"][3]["details"]
        self.assertEqual(st4["agentJobStatus"]["terminal"], True)
        self.assertEqual(st4["agentJobStatus"]["phase"], "cancelled")
        self.assertIsNone(st4["agentJobStatus"]["manifest"])
        self.assertEqual(st4["publicLatestBefore"], "rel-bundle-1.2.0")
        self.assertEqual(st4["publicLatestAfter"], "rel-bundle-1.0.0")
        self.assertEqual(st4["revokedDirectHttpStatus"], 410)


if __name__ == "__main__":
    unittest.main()
