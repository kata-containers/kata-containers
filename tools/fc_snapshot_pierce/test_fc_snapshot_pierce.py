#!/usr/bin/env python3
"""Focused regression tests for Firecracker snapshot piercing helpers."""

from __future__ import annotations

import types
import unittest
from unittest import mock

import probe_41_firecracker as probe
import run_fc_snapshot_pierce as runner


class ProbeDiscoveryTests(unittest.TestCase):
    def test_discovery_uses_sudo_and_reports_both_visibility_scopes(self) -> None:
        self.assertIn("=== SUDO_DISCOVERY ===", probe.DISCOVERY_CMD)
        self.assertIn("=== FIRECRACKER_SOCKETS_UNPRIVILEGED ===", probe.DISCOVERY_CMD)
        self.assertIn("=== FIRECRACKER_SOCKETS_PRIVILEGED ===", probe.DISCOVERY_CMD)
        self.assertIn("sudo -n find /run/vc/firecracker", probe.DISCOVERY_CMD)

    def test_visibility_summary_identifies_sudo_only_socket(self) -> None:
        output = """
=== SUDO_DISCOVERY ===
available
=== FIRECRACKER_SOCKETS_UNPRIVILEGED ===
=== FIRECRACKER_SOCKETS_PRIVILEGED ===
/run/vc/firecracker/sandbox/root/run/firecracker.socket
"""
        self.assertEqual(
            probe.discovery_access_summary(output),
            {
                "sudo_available": True,
                "unprivileged_socket_count": 0,
                "privileged_socket_count": 1,
                "socket_visibility": "visible-with-sudo-only",
            },
        )

    def test_target_discovery_prefers_privileged_socket_inventory(self) -> None:
        output = """
=== FIRECRACKER_PROCESSES ===
=== FIRECRACKER_SOCKETS_UNPRIVILEGED ===
=== FIRECRACKER_SOCKETS_PRIVILEGED ===
/run/vc/firecracker/sandbox/root/run/firecracker.socket
"""
        targets = probe.find_firecracker_targets("10.50.6.6", output)
        self.assertEqual(len(targets), 1)
        self.assertEqual(targets[0].sandbox_hint, "sandbox")


class RunnerValidationTests(unittest.TestCase):
    def test_artifact_check_uses_sudo_when_tool_uses_sudo(self) -> None:
        command = runner.snapshot_file_check_command(
            "/root/memory", "/root/state", use_sudo=True
        )
        self.assertEqual(
            command,
            "sudo -n test -s /root/memory && sudo -n test -s /root/state && "
            "sudo -n stat -c '%n size=%s mode=%a owner=%U:%G' /root/memory /root/state",
        )

    def test_running_firecracker_state_is_not_unbooted(self) -> None:
        output = 'instance state: {"id":"candidate","state":"Running"}'
        self.assertEqual(runner.firecracker_instance_state(output), "Running")
        self.assertFalse(runner.is_unbooted_firecracker_state("Running"))
        self.assertTrue(runner.is_unbooted_firecracker_state("Not started"))

    def test_restore_layout_gate_blocks_missing_or_nonconclusive_report(self) -> None:
        source = {"socket_path": "/run/source.sock", "jailer_root": "/run/source"}
        for report in (None, {"layout_match": False}, {"layout_match": "incomplete"}):
            gate = runner.validate_restore_layout_report(report, source, "/run/target.sock", "/run/target")
            self.assertFalse(gate["allowed"])

    def complete_report(self) -> dict[str, object]:
        return {
            "schema_version": 2,
            "authorization": "positive-restore-layout-replay-proven",
            "layout_match": True,
            "target": {"state": "Not started", "socket_path": "/run/target.sock", "jailer_root": "/run/target"},
            "source": {"socket_path": "/run/source.sock", "jailer_root": "/run/source"},
            "comparison": {"field_evidence": [{"field": field, "match": True} for field in runner.REQUIRED_LAYOUT_FIELDS]},
            "snapshot_staging": {"status": "ok"},
        }

    def test_restore_layout_gate_requires_complete_positive_evidence(self) -> None:
        source = {"socket_path": "/run/source.sock", "jailer_root": "/run/source"}
        complete_gate = runner.validate_restore_layout_report(self.complete_report(), source, "/run/target.sock", "/run/target")
        self.assertTrue(complete_gate["allowed"])
        self.assertEqual(complete_gate["reason"], "restore-layout-replay-proven")
        under_evidenced = self.complete_report()
        under_evidenced["comparison"] = {"field_evidence": [{"field": "machine_config", "match": True}]}
        self.assertFalse(runner.validate_restore_layout_report(under_evidenced, source, "/run/target.sock", "/run/target")["allowed"])
        mismatch = self.complete_report()
        mismatch["comparison"] = {"field_evidence": [{"field": field, "match": field != "drives"} for field in runner.REQUIRED_LAYOUT_FIELDS]}
        self.assertFalse(runner.validate_restore_layout_report(mismatch, source, "/run/target.sock", "/run/target")["allowed"])
        unstaged = self.complete_report()
        unstaged["snapshot_staging"] = {"status": "failed"}
        self.assertFalse(runner.validate_restore_layout_report(unstaged, source, "/run/target.sock", "/run/target")["allowed"])

    def test_restore_attempt_blocks_unproven_reports_before_remote_actions(self) -> None:
        args = types.SimpleNamespace(
            restore_socket="/run/target.sock", restore_jailer_root="/run/target",
            restore_layout_report=None, restore_confirm_fresh=True,
            restore_confirm_unbooted=True, restore_confirm_matching_layout=True,
            restore_mem_file="/tmp/fc-snapshot-pierce/memory",
            restore_state_file="/tmp/fc-snapshot-pierce/state",
            command_timeout=180,
            use_sudo=True,
            tool="/tmp/fc-snapshot-tool",
        )
        source = {"socket_path": "/run/source.sock", "jailer_root": "/run/source"}
        poc1 = {"status": "ok", "snapshot_paths": {}}
        for report in (
            None,
            {"layout_match": False},
            {"layout_match": "incomplete"},
            {"layout_match": True, "comparison": {"field_evidence": []}},
        ):
            args.restore_layout_report = report
            with mock.patch.object(runner, "remote_command", side_effect=AssertionError("must not preflight, stage, or restore")):
                result = runner.restore_attempt(object(), source, args, poc1)
            self.assertEqual(result["status"], "blocked")
            self.assertEqual(result["blocker_type"], "evidence")

    def test_restore_attempt_runs_stage_and_restore_with_positive_evidence(self) -> None:
        args = types.SimpleNamespace(
            restore_socket="/run/target.sock",
            restore_jailer_root="/run/target",
            restore_layout_report=self.complete_report(),
            restore_mem_file="/tmp/fc-snapshot-pierce/memory",
            restore_state_file="/tmp/fc-snapshot-pierce/state",
            command_timeout=180,
            use_sudo=True,
            tool="/tmp/fc-snapshot-tool",
        )
        source = {"socket_path": "/run/source.sock", "jailer_root": "/run/source"}
        poc1 = {
            "status": "ok",
            "snapshot_paths": {
                "host_memory": "/run/source/root/tmp/fc-snapshot-pierce/memory",
                "host_state": "/run/source/root/tmp/fc-snapshot-pierce/state",
            },
        }
        with mock.patch.object(runner, "stage_snapshot_for_restore", return_value={"status": "ok", "paths": {}}) as stage_mock, \
             mock.patch.object(runner, "remote_command", side_effect=[
                 {"rc": 0, "stdout": "restore ok", "stderr": ""},
                 {"rc": 0, "stdout": "instance state: {\"id\":\"candidate\",\"state\":\"Running\"}", "stderr": ""},
             ]) as remote_mock:
            result = runner.restore_attempt(object(), source, args, poc1)
        self.assertEqual(result["status"], "ok")
        self.assertEqual(result["reason"], "load-snapshot-succeeded")
        stage_mock.assert_called_once()
        self.assertEqual(remote_mock.call_count, 2)


if __name__ == "__main__":
    unittest.main()
