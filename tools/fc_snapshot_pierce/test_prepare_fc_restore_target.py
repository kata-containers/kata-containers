#!/usr/bin/env python3
"""Focused tests for the pre-boot Firecracker restore-target helper."""

from __future__ import annotations

import unittest

import prepare_fc_restore_target as helper


class RestoreTargetHelperTests(unittest.TestCase):
    def test_target_paths_match_kata_jailer_layout(self) -> None:
        root, socket = helper.target_paths("/run/vc", "restore-target")
        self.assertEqual(root, "/run/vc/firecracker/restore-target/root")
        self.assertEqual(socket, "/run/vc/firecracker/restore-target/root/run/firecracker.socket")

    def test_launch_uses_jailer_without_boot_configuration(self) -> None:
        command = helper.launch_command("/usr/bin/jailer", "/usr/bin/firecracker", "restore-target", "/run/vc")
        self.assertIn("sudo -n /usr/bin/jailer ", command)
        self.assertIn("--daemonize", command)
        self.assertIn("mount --bind", command)
        self.assertIn("remount,bind,exec", command)
        self.assertIn("--api-sock /run/firecracker.socket", command)
        self.assertNotIn("--config-file", command)
        self.assertNotIn("--seccomp-level", command)
        self.assertNotIn("InstanceStart", command)
        self.assertNotIn("--boot-source", command)

    def test_launch_can_place_jailer_in_cgroup_before_fork(self) -> None:
        command = helper.launch_command(
            "/usr/bin/jailer",
            "/usr/bin/firecracker",
            "restore-target",
            "/run/vc",
            "/kubepods.slice:cri-containerd:source",
        )
        self.assertIn("cgroup.procs", command)
        self.assertIn("printf", command)
        self.assertIn("exec /usr/bin/jailer", command)

    def test_state_parser_accepts_only_explicit_preboot_state(self) -> None:
        self.assertTrue(helper.has_not_started_response({"rc": 0, "stdout": 'HTTP/1.1 200 OK\r\n\r\n{"state":"Not started"}'}))
        self.assertFalse(helper.has_not_started_response({"rc": 0, "stdout": '{"state":"Running"}'}))
        self.assertFalse(helper.has_not_started_response({"rc": 1, "stdout": '{"state":"Not started"}'}))

    def test_binary_discovery_reports_host_candidates_and_live_exe_views(self) -> None:
        command = helper.binary_discovery_command()
        self.assertIn("HOST_JAILER_CANDIDATES", command)
        self.assertIn("HOST_FIRECRACKER_CANDIDATES", command)
        self.assertIn("LIVE_PROCESS_EXE_VIEWS", command)
        self.assertIn("/proc/", command)
        self.assertIn("/opt/kata/bin/firecracker", command)
        self.assertIn("/opt/kata/bin/jailer", command)
        self.assertIn("sudo -n", command)

    def test_posix_path_rejects_windows_converted_remote_paths(self) -> None:
        self.assertEqual(helper.posix_path("/opt/kata/bin/jailer"), "/opt/kata/bin/jailer")
        with self.assertRaises(Exception):
            helper.posix_path("C:/Program Files/Git/opt/kata/bin/jailer")

    def test_http_json_parser_reads_firecracker_response(self) -> None:
        response = b'HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{"state":"Not started"}'
        self.assertEqual(helper.parse_http_json_response(response), {"state": "Not started"})

    def test_api_get_reads_content_length_without_waiting_for_socket_eof(self) -> None:
        command = helper.api_get_command("/run/firecracker.socket", "/machine-config")
        self.assertIn("content-length", command)
        self.assertIn("while len(body) < content_length", command)
        self.assertNotIn("while True:", command)

    def test_capture_uses_single_vm_config_endpoint(self) -> None:
        self.assertEqual(helper.layout_capture_endpoint(), "/vm/config")

    def test_firecracker_pid_command_reads_pid_file_from_jail(self) -> None:
        command = helper.firecracker_pid_command("/run/vc/firecracker/restore-target/root")
        self.assertIn("firecracker.pid", command)
        self.assertIn("sudo -n cat", command)

    def test_move_pid_to_cgroup_writes_cgroup_procs(self) -> None:
        command = helper.move_pid_to_cgroup_command(1234, "/kata_overhead/example")
        self.assertIn("cgroup.procs", command)
        self.assertIn("1234", command)
        self.assertIn("/sys/fs/cgroup/kata_overhead/example/cgroup.procs", command)

    def test_cgroup_path_accepts_systemd_style_absolute_path(self) -> None:
        self.assertEqual(
            helper.cgroup_path("/kubepods-besteffort-podx.slice:cri-containerd:abc"),
            "/kubepods-besteffort-podx.slice:cri-containerd:abc",
        )
        with self.assertRaises(Exception):
            helper.cgroup_path("kata_overhead/example")

    def test_normalization_preserves_device_order_and_explicit_local_rewrites(self) -> None:
        config = {
            "machine-config": {"vcpu_count": 2},
            "boot-source": {"kernel_image_path": "/vmlinux", "boot_args": "console=ttyS0"},
            "drives": [{"drive_id": "root"}, {"drive_id": "data"}],
            "network-interfaces": [
                {"iface_id": "eth0", "host_dev_name": "tap-source-0"},
                {"iface_id": "eth1", "host_dev_name": "tap-source-1"},
            ],
            "vsock": {"guest_cid": 3, "uds_path": "/run/source-vsock"},
        }
        layout = helper.normalize_layout(config, {"memory_file": "/snapshot/memory", "state_file": "/snapshot/state"})
        self.assertEqual([drive["drive_id"] for drive in layout["drives"]], ["root", "data"])
        self.assertEqual([interface["iface_id"] for interface in layout["network_interfaces"]], ["eth0", "eth1"])
        self.assertEqual(layout["target_local_rewrites"]["tap_names"], ["tap-source-0", "tap-source-1"])
        self.assertEqual(layout["target_local_rewrites"]["vsock_uds_path"], "/run/source-vsock")

    def test_compare_layouts_accepts_only_explicit_target_local_rewrites(self) -> None:
        source = helper.normalize_layout(
            {"machine-config": {}, "boot-source": {}, "drives": [], "network-interfaces": [{"iface_id": "eth0", "host_dev_name": "tap-source"}], "vsock": {"guest_cid": 3, "uds_path": "/source"}},
            {"memory_file": "/snapshot/memory", "state_file": "/snapshot/state"},
        )
        target = helper.normalize_layout(
            {"machine-config": {}, "boot-source": {}, "drives": [], "network-interfaces": [{"iface_id": "eth0", "host_dev_name": "tap-target"}], "vsock": {"guest_cid": 3, "uds_path": "/target"}},
            {"memory_file": "/snapshot/memory", "state_file": "/snapshot/state"},
        )
        comparison = helper.compare_layouts(source, target, "Not started")
        self.assertTrue(comparison["layout_match"])
        self.assertIn("network_interfaces", comparison["target_local_rewrites"])
        changed = dict(target, boot_source={"kernel_image_path": "/other"})
        self.assertFalse(helper.compare_layouts(source, changed, "Not started")["layout_match"])

    def test_layout_requires_snapshot_input_facts(self) -> None:
        config = {"machine-config": {}, "boot-source": {}, "drives": [], "network-interfaces": [], "vsock": None}
        self.assertEqual(helper.normalize_layout(config, {"memory_file": None, "state_file": None}), {})

    def test_layout_requires_all_config_facts(self) -> None:
        self.assertEqual(
            helper.normalize_layout({"machine-config": {}, "boot-source": {}, "drives": []}, {"memory_file": "/memory", "state_file": "/state"}),
            {},
        )
        self.assertEqual(
            helper.normalize_layout({"machine-config": {}, "drives": [], "network-interfaces": [], "vsock": None}, {"memory_file": "/memory", "state_file": "/state"}),
            {},
        )

    def test_compare_layouts_fails_closed_for_missing_facts_or_running_target(self) -> None:
        incomplete = helper.compare_layouts({}, {}, "Not started")
        self.assertEqual(incomplete["layout_match"], "incomplete")
        complete = helper.normalize_layout(
            {"machine-config": {}, "boot-source": {}, "drives": [], "network-interfaces": [], "vsock": None},
            {"memory_file": "/snapshot/memory", "state_file": "/snapshot/state"},
        )
        running = helper.compare_layouts(complete, complete, "Running")
        self.assertFalse(running["layout_match"])
        self.assertEqual(running["reason"], "target-not-not-started")


if __name__ == "__main__":
    unittest.main()
