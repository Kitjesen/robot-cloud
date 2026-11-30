#!/usr/bin/env python3
"""Unit tests for migrate_robot_can_and_rust.py."""

from __future__ import annotations

import unittest

import migrate_robot_can_and_rust as tool


class MigrateRobotCanAndRustTests(unittest.TestCase):
    def test_build_udev_rules_prefers_distinct_serials_and_falls_back_to_usb_port(self) -> None:
        distinct = [
            tool.CanDeviceInfo(iface="can0", usb_port="1-1.1", serial="SN-001", vendor_id="1d50", product_id="606f"),
            tool.CanDeviceInfo(iface="can1", usb_port="1-1.2", serial="SN-002", vendor_id="1d50", product_id="606f"),
            tool.CanDeviceInfo(iface="can2", usb_port="1-1.3", serial="SN-003", vendor_id="1d50", product_id="606f"),
            tool.CanDeviceInfo(iface="can3", usb_port="1-1.4", serial="SN-004", vendor_id="1d50", product_id="606f"),
        ]
        rules_serial = tool.build_udev_can_rules(distinct)
        self.assertIn('ATTRS{serial}=="SN-001"', rules_serial)
        self.assertIn('NAME="can3"', rules_serial)
        self.assertNotIn("KERNELS==", rules_serial)

        # Cheap adapters with identical/empty serials fall back to physical USB hub ports.
        identical_serial = [
            tool.CanDeviceInfo(iface="can0", usb_port="1-2.1", serial="00000000", vendor_id="1d50", product_id="606f"),
            tool.CanDeviceInfo(iface="can1", usb_port="1-2.2", serial="00000000", vendor_id="1d50", product_id="606f"),
            tool.CanDeviceInfo(iface="can2", usb_port="1-2.3", serial="00000000", vendor_id="1d50", product_id="606f"),
            tool.CanDeviceInfo(iface="can3", usb_port="1-2.4", serial="00000000", vendor_id="1d50", product_id="606f"),
        ]
        rules_port = tool.build_udev_can_rules(identical_serial)
        self.assertIn('KERNELS=="1-2.1", NAME="can0"', rules_port)
        self.assertIn('KERNELS=="1-2.4", NAME="can3"', rules_port)
        self.assertNotIn("ATTRS{serial}", rules_port)

        # Missing adapter fails closed.
        with self.assertRaises(tool.MigrationGuardError) as ctx:
            tool.build_udev_can_rules(distinct[:3])
        self.assertEqual(ctx.exception.code, "can_adapter_count_mismatch")

    def test_disabled_leg_lift_scoring_identifies_reversed_can_mapping_and_rejects_ambiguity(self) -> None:
        baseline = {
            "can0": {0x101: bytes([10, 20, 30, 40, 0, 0, 0, 0])},
            "can1": {0x101: bytes([10, 20, 30, 40, 0, 0, 0, 0])},
            "can2": {0x101: bytes([10, 20, 30, 40, 0, 0, 0, 0])},
            "can3": {0x101: bytes([10, 20, 30, 40, 0, 0, 0, 0])},
        }
        # Simulate lifting FR leg wired to can2 (reversed dog!) while others stay quiet.
        motion_fr = {
            "can0": [(0x101, bytes([10, 21, 30, 40, 0, 0, 0, 0]))],
            "can1": [(0x101, bytes([10, 20, 31, 40, 0, 0, 0, 0]))],
            "can2": [(0x101, bytes([80, 95, 30, 40, 0, 0, 0, 0]))],
            "can3": [(0x101, bytes([10, 20, 30, 40, 0, 0, 0, 0]))],
        }
        scores = tool.score_can_motion_delta(baseline, motion_fr)
        picked = tool.pick_winning_can_iface("FR", scores)
        self.assertEqual(picked.iface, "can2")
        self.assertGreater(picked.confidence_ratio, 10.0)

        # Ambiguous simultaneous movement on two buses fails closed.
        ambiguous = {"can0": 90.0, "can1": 80.0, "can2": 2.0, "can3": 1.0}
        with self.assertRaises(tool.MigrationGuardError) as ctx_amb:
            tool.pick_winning_can_iface("FL", ambiguous)
        self.assertEqual(ctx_amb.exception.code, "can_motion_ambiguous")

        # Weak signal fails closed.
        weak = {"can0": 3.0, "can1": 1.0, "can2": 0.0, "can3": 0.0}
        with self.assertRaises(tool.MigrationGuardError) as ctx_weak:
            tool.pick_winning_can_iface("RR", weak)
        self.assertEqual(ctx_weak.exception.code, "can_motion_too_weak")

    def test_motor_enabled_safety_interlock_blocks_leg_lift(self) -> None:
        with self.assertRaises(tool.MigrationGuardError) as ctx:
            tool.assert_motors_disabled_for_detection({"motor_output_enabled": True})
        self.assertEqual(ctx.exception.code, "motor_output_enabled")
        tool.assert_motors_disabled_for_detection({"motor_output_enabled": False})
        tool.assert_motors_disabled_for_detection(None)

    def test_upsert_can_ifaces_and_readiness_guardrails(self) -> None:
        original = "# hardware config\nDOSO_MODEL=THUNDER 01\nDOSO_CAN_IFACES=can0,can1,can2,can3\nFOO=bar\n"
        updated = tool.upsert_can_ifaces_in_env(original, ["can2", "can3", "can1", "can0"])
        self.assertIn("DOSO_CAN_IFACES=can2,can3,can1,can0\n", updated)
        self.assertIn("DOSO_MODEL=THUNDER 01\n", updated)
        self.assertIn("FOO=bar\n", updated)
        self.assertEqual(updated.count("DOSO_CAN_IFACES="), 1)

        # Legacy robot (no doso-brainstem.service) blocked.
        legacy = tool.evaluate_robot_readiness(
            brainstem_unit_loaded=False,
            brainstem_env_text="",
            udev_rules_present=False,
        )
        self.assertFalse(legacy["otaBootstrapAllowed"])
        self.assertIn("legacy_robot_migration_required", legacy["blockers"])
        self.assertIn("robot_can_mapping_missing", legacy["blockers"])

        # Rust dog with CAN mapping (like Dog 3 before udev lock) allowed with warning.
        dog3 = tool.evaluate_robot_readiness(
            brainstem_unit_loaded=True,
            brainstem_env_text=updated,
            udev_rules_present=False,
            motor_output_enabled=False,
        )
        self.assertTrue(dog3["otaBootstrapAllowed"])
        self.assertEqual(dog3["canIfaces"], "can2,can3,can1,can0")
        self.assertIn("robot_udev_rules_missing", dog3["warnings"])


if __name__ == "__main__":
    unittest.main()
