#!/usr/bin/env python3
"""Prepare a distinct, pre-boot jailed Firecracker target on an approved host.

This helper starts the same Firecracker binary under jailer without booting a
guest, waits for an API-ready ``Not started`` target, and can optionally replay
source configuration plus stage restore snapshot inputs into the fresh jail. It
never sends load-snapshot itself, but when replay and staging evidence are both
complete it emits an auditable positive authorization report for the separate
restore runner.
"""

from __future__ import annotations

import argparse
import json
import posixpath
import shlex
import socket
import sys
import time
from pathlib import Path
from typing import Any

import re

try:
    import paramiko
except ImportError as exc:  # pragma: no cover - exercised by a user's Python environment
    raise SystemExit(f"paramiko is required: {exc}") from exc


HOST_PATTERNS = {
    "41-main": ("10.50.6.41", "bocloud", r"10\.50\.6\.41机器\s*账号密码bocloud/([^\s]+)"),
    "41-compute": ("10.50.6.6", "bocloud", r"10\.50\.6\.6\s+bocloud/([^\s]+)"),
}
SENSITIVE_RE = re.compile(r"(?i)\b(?:password|passwd|token|authorization|secret|apikey|api-key|access-key|secret-key)\s*[:=]\s*\S+")


def redact(value: str) -> str:
    return SENSITIVE_RE.sub("<redacted>", value)


def parse_team_file(team_path: Path, selected_hosts: tuple[str, ...] | None = None) -> dict[str, tuple[str, str, str]]:
    text = team_path.read_text(encoding="utf-8", errors="replace")
    parsed: dict[str, tuple[str, str, str]] = {}
    for name in selected_hosts or tuple(HOST_PATTERNS):
        address, username, pattern = HOST_PATTERNS[name]
        match = re.search(pattern, text)
        if not match:
            raise ValueError(f"approved credential pattern not found for {name}")
        parsed[name] = (address, username, match.group(1))
    return parsed


def ssh_connect(host: str, username: str, password: str, timeout: int, known_hosts: Path | None) -> Any:
    client = paramiko.SSHClient()
    if known_hosts:
        client.load_host_keys(str(known_hosts))
    else:
        client.load_system_host_keys()
    client.set_missing_host_key_policy(paramiko.RejectPolicy())
    client.connect(hostname=host, username=username, password=password, timeout=timeout, banner_timeout=timeout, auth_timeout=timeout, look_for_keys=False, allow_agent=False)
    return client


def ssh_run(client: Any, command: str, timeout: int) -> tuple[int, str, str]:
    stdin, stdout, stderr = client.exec_command(command, timeout=timeout)
    stdin.close()
    rc = stdout.channel.recv_exit_status()
    return rc, stdout.read().decode("utf-8", "replace"), stderr.read().decode("utf-8", "replace")


DEFAULT_CHROOT_BASE = "/run/vc"
DEFAULT_TARGET_ID = "task26-29-restore-preboot"
REQUIRED_LAYOUT_FIELDS = (
    "machine_config",
    "boot_source",
    "drives",
    "network_interfaces",
    "vsock",
    "snapshot_inputs",
)
NEGATIVE_ONLY_AUTHORIZATION = "negative-only-target-layout-replay-not-implemented"
POSITIVE_LAYOUT_AUTHORIZATION = "positive-restore-layout-replay-proven"


def shell_join(parts: list[str]) -> str:
    return " ".join(shlex.quote(part) for part in parts)


def remote_command(client: Any, command: str, timeout: int) -> dict[str, Any]:
    started = time.monotonic()
    try:
        rc, stdout, stderr = ssh_run(client, command, timeout)
        return {
            "command": command,
            "rc": rc,
            "stdout": redact(stdout),
            "stderr": redact(stderr),
            "duration_ms": round((time.monotonic() - started) * 1000),
        }
    except Exception as exc:  # Paramiko reports multiple transport exception types.
        return {
            "command": command,
            "rc": None,
            "stdout": "",
            "stderr": redact(str(exc)),
            "duration_ms": round((time.monotonic() - started) * 1000),
            "transport_error": True,
        }


def result_ok(result: dict[str, Any]) -> bool:
    return result.get("rc") == 0


def target_paths(chroot_base: str, target_id: str) -> tuple[str, str]:
    root = f"{chroot_base.rstrip('/')}/firecracker/{target_id}/root"
    return root, f"{root}/run/firecracker.socket"


def launch_command(
    jailer: str,
    firecracker: str,
    target_id: str,
    chroot_base: str,
    launch_in_cgroup: str | None = None,
) -> str:
    """Launch a jailed VMM with a distinct API socket and no InstanceStart request."""
    root, _ = target_paths(chroot_base, target_id)
    args = shell_join([
        jailer,
        "--id", target_id,
        "--exec-file", firecracker,
        "--uid", "0",
        "--gid", "0",
        "--chroot-base-dir", chroot_base,
        "--daemonize",
        "--",
        "--api-sock", "/run/firecracker.socket",
    ])
    launch = "sudo -n " + args
    if launch_in_cgroup:
        cgroup_procs = posixpath.join("/sys/fs/cgroup", launch_in_cgroup.lstrip("/"), "cgroup.procs")
        launch = "sudo -n sh -c " + shlex.quote(
            f"printf '%s\\n' $$ > {shlex.quote(cgroup_procs)} && exec {args}"
        )
    return " && ".join([
        f"sudo -n mkdir -p {shlex.quote(root)}",
        f"sudo -n mount --bind {shlex.quote(root)} {shlex.quote(root)}",
        f"sudo -n mount -o remount,bind,exec {shlex.quote(root)}",
        launch,
    ])


def binary_discovery_command() -> str:
    """Report host-executable candidates and live process exe views separately."""
    return (
        "sudo -n sh -c "
        + shlex.quote(
            "printf \"HOST_JAILER_CANDIDATES\\n\"; "
            "for p in /usr/bin/jailer /usr/local/bin/jailer /opt/kata/bin/jailer; do test -x $p && printf '%s\\n' $p; done | sort -u; "
            "printf \"HOST_FIRECRACKER_CANDIDATES\\n\"; "
            "for p in /opt/kata/bin/firecracker /usr/bin/firecracker /usr/local/bin/firecracker; do test -x $p && printf '%s\\n' $p; done | sort -u; "
            "printf \"LIVE_PROCESS_EXE_VIEWS\\n\"; "
            "for p in $(pgrep -x firecracker || true); do readlink -f /proc/$p/exe; done | sort -u"
        )
    )


def state_command(socket_path: str) -> str:
    """Use only Python's stdlib on the remote host to issue GET / over Unix socket."""
    program = (
        "import socket,sys; "
        f"s=socket.socket(socket.AF_UNIX); s.connect({socket_path!r}); "
        "s.sendall(b'GET / HTTP/1.0\\r\\n\\r\\n'); "
        "sys.stdout.buffer.write(s.recv(65536))"
    )
    return "sudo -n python3 -c " + shlex.quote(program)


def parse_http_json_response(response: bytes) -> dict[str, Any]:
    """Parse a successful JSON HTTP response from Firecracker's Unix API."""
    _, separator, body = response.partition(b"\r\n\r\n")
    if not separator:
        raise ValueError("HTTP response has no header/body separator")
    status_line = response.split(b"\r\n", 1)[0]
    if b" 200 " not in status_line:
        raise ValueError(f"unexpected Firecracker HTTP status: {status_line.decode('ascii', 'replace')}")
    payload = json.loads(body.decode("utf-8"))
    if not isinstance(payload, dict):
        raise ValueError("Firecracker response is not a JSON object")
    return payload


def unix_http_get(socket_path: str, endpoint: str) -> dict[str, Any]:
    """Fetch a Firecracker JSON endpoint with only the Python standard library."""
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.connect(socket_path)
        client.sendall(f"GET {endpoint} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".encode("ascii"))
        response = bytearray()
        while chunk := client.recv(65536):
            response.extend(chunk)
    return parse_http_json_response(bytes(response))


def api_get_command(socket_path: str, endpoint: str) -> str:
    """Issue one JSON GET without relying on Firecracker to close the socket."""
    program = "\n".join([
        "import json, socket",
        "s = socket.socket(socket.AF_UNIX)",
        f"s.connect({socket_path!r})",
        f"s.sendall({('GET ' + endpoint + ' HTTP/1.1\\r\\nHost: localhost\\r\\nConnection: close\\r\\n\\r\\n')!r}.encode())",
        "response = b''",
        "while b'\\r\\n\\r\\n' not in response:",
        "    response += s.recv(65536)",
        "headers, body = response.split(b'\\r\\n\\r\\n', 1)",
        "content_length = next(int(line.split(b':', 1)[1].strip()) for line in headers.split(b'\\r\\n')[1:] if line.lower().startswith(b'content-length:'))",
        "while len(body) < content_length:",
        "    body += s.recv(65536)",
        "print(json.dumps(json.loads(body[:content_length].decode())))",
    ])
    return "sudo -n python3 -c " + shlex.quote(program)


def has_not_started_response(result: dict[str, Any]) -> bool:
    try:
        _, _, body = result.get("stdout", "").partition("\r\n\r\n")
        return result_ok(result) and json.loads(body).get("state") == "Not started"
    except (json.JSONDecodeError, AttributeError):
        return False


def response_json(result: dict[str, Any]) -> dict[str, Any] | None:
    """Parse remote stdlib JSON output without accepting malformed evidence."""
    if not result_ok(result):
        return None
    try:
        parsed = json.loads(result.get("stdout", ""))
    except json.JSONDecodeError:
        return None
    return parsed if isinstance(parsed, dict) else None


def api_put_command(socket_path: str, endpoint: str, body: dict[str, Any]) -> str:
    """Issue one JSON PUT on the remote host with only Python stdlib."""
    program = "\n".join([
        "import json, socket, sys",
        f"body = json.dumps({body!r}).encode('utf-8')",
        "request = (",
        f"    'PUT {endpoint} HTTP/1.1\\r\\n'",
        "    'Host: localhost\\r\\n'",
        "    'Content-Type: application/json\\r\\n'",
        "    f'Content-Length: {len(body)}\\r\\n'",
        "    'Connection: close\\r\\n\\r\\n'",
        ").encode('ascii') + body",
        "s = socket.socket(socket.AF_UNIX)",
        f"s.connect({socket_path!r})",
        "s.sendall(request)",
        "response = b''",
        "while True:",
        "    chunk = s.recv(65536)",
        "    if not chunk:",
        "        break",
        "    response += chunk",
        "sys.stdout.buffer.write(response)",
    ])
    return "sudo -n python3 -c " + shlex.quote(program)


def snapshot_file_stat(client: Any, path: str, timeout: int) -> dict[str, Any]:
    """Collect file presence/size evidence for one restore input."""
    command = (
        "sudo -n python3 -c "
        + shlex.quote(
            "import json, os, sys; "
            f"path = {path!r}; "
            "st = os.stat(path); "
            "print(json.dumps({'path': path, 'size': st.st_size, 'mode': oct(st.st_mode & 0o777)}))"
        )
    )
    result = remote_command(client, command, timeout)
    return {"command": result, "json": response_json(result)}


def stage_restore_inputs(client: Any, source_memory: str, source_state: str, target_memory: str, target_state: str, timeout: int) -> dict[str, Any]:
    """Copy source snapshot inputs into the fresh restore target jail and verify them."""
    target_dir = posixpath.dirname(target_memory)
    commands = [
        remote_command(client, f"sudo -n mkdir -p {shlex.quote(target_dir)}", timeout),
        remote_command(
            client,
            " && ".join([
                f"sudo -n cp {shlex.quote(source_memory)} {shlex.quote(target_memory)}",
                f"sudo -n cp {shlex.quote(source_state)} {shlex.quote(target_state)}",
            ]),
            timeout,
        ),
    ]
    target_memory_stat = snapshot_file_stat(client, target_memory, timeout)
    target_state_stat = snapshot_file_stat(client, target_state, timeout)
    status = "ok" if all(result_ok(command) for command in commands) and target_memory_stat["json"] and target_state_stat["json"] else "failed"
    return {
        "status": status,
        "commands": commands,
        "target_memory": target_memory_stat,
        "target_state": target_state_stat,
    }


def replay_target_config(client: Any, socket_path: str, source_config: dict[str, Any], timeout: int) -> dict[str, Any]:
    """Replay the source VM layout onto the fresh target without starting a guest."""
    operations = [
        ("machine_config", "/machine-config", source_config.get("machine-config")),
        ("boot_source", "/boot-source", source_config.get("boot-source")),
        ("drives", "/drives", source_config.get("drives")),
        ("network_interfaces", "/network-interfaces", source_config.get("network-interfaces")),
        ("vsock", "/vsock", source_config.get("vsock")),
    ]
    evidence: list[dict[str, Any]] = []
    overall_ok = True
    for name, endpoint, payload in operations:
        if payload is None:
            evidence.append({"field": name, "skipped": True, "reason": "source-field-missing"})
            overall_ok = False
            continue
        if name in {"drives", "network_interfaces"}:
            if not isinstance(payload, list) or not payload:
                evidence.append({"field": name, "skipped": True, "reason": "source-field-empty"})
                overall_ok = False
                continue
            field_commands = []
            for item in payload:
                command = remote_command(client, api_put_command(socket_path, endpoint, item), timeout)
                field_commands.append({"command": command})
                overall_ok = overall_ok and result_ok(command)
            evidence.append({"field": name, "commands": field_commands})
            continue
        command = remote_command(client, api_put_command(socket_path, endpoint, payload), timeout)
        evidence.append({"field": name, "command": command})
        overall_ok = overall_ok and result_ok(command)
    return {"status": "ok" if overall_ok else "failed", "evidence": evidence}


def normalize_layout(config: dict[str, Any], snapshot_inputs: dict[str, Any]) -> dict[str, Any]:
    """Preserve restoration-relevant order while separating intentional local rewrites."""
    if not all(isinstance(snapshot_inputs.get(field), str) and snapshot_inputs[field] for field in ("memory_file", "state_file")):
        return {}
    if not all(field in config for field in ("machine-config", "boot-source", "drives", "network-interfaces", "vsock")):
        return {}
    interfaces = config.get("network-interfaces")
    drives = config.get("drives")
    vsock = config.get("vsock")
    if not all(isinstance(value, list) for value in (drives, interfaces)) or not isinstance(vsock, (dict, type(None))):
        return {}
    normalized_interfaces = [{key: value for key, value in interface.items() if key != "host_dev_name"} for interface in interfaces if isinstance(interface, dict)]
    if len(normalized_interfaces) != len(interfaces):
        return {}
    local_taps = [interface.get("host_dev_name") for interface in interfaces]
    if any(not isinstance(name, str) or not name for name in local_taps):
        return {}
    if vsock is not None and not isinstance(vsock.get("guest_cid"), int):
        return {}
    normalized_vsock = None if vsock is None else {key: value for key, value in vsock.items() if key != "uds_path"}
    return {
        "machine_config": config.get("machine-config"),
        "boot_source": config.get("boot-source"),
        "drives": drives,
        "network_interfaces": normalized_interfaces,
        "vsock": normalized_vsock,
        "snapshot_inputs": snapshot_inputs,
        "target_local_rewrites": {
            "tap_names": local_taps,
            "vsock_uds_path": None if vsock is None else vsock.get("uds_path"),
            "jailer_root": "target-local",
            "api_socket": "target-local",
            "target_id_pid": "target-local",
        },
    }


def compare_layouts(source: dict[str, Any], target: dict[str, Any], target_state: str | None) -> dict[str, Any]:
    """Return field evidence and reject unknown facts or a started target."""
    required = (*REQUIRED_LAYOUT_FIELDS, "target_local_rewrites")
    missing = [field for field in required if field not in source or field not in target]
    if missing:
        return {"layout_match": "incomplete", "reason": "required-layout-facts-missing", "missing_fields": missing, "field_evidence": []}
    if target_state != "Not started":
        return {"layout_match": False, "reason": "target-not-not-started", "field_evidence": []}
    fields = REQUIRED_LAYOUT_FIELDS
    evidence = [{"field": field, "match": source[field] == target[field]} for field in fields]
    return {
        "layout_match": all(item["match"] for item in evidence),
        "reason": "layouts-match" if all(item["match"] for item in evidence) else "layout-fields-differ",
        "field_evidence": evidence,
        "target_local_rewrites": {
            "network_interfaces": {"source_tap_names": source["target_local_rewrites"]["tap_names"], "target_tap_names": target["target_local_rewrites"]["tap_names"]},
            "vsock_uds_path": {"source": source["target_local_rewrites"]["vsock_uds_path"], "target": target["target_local_rewrites"]["vsock_uds_path"]},
        },
    }


def firecracker_pid_command(jailer_root: str) -> str:
    """Read the post-fork Firecracker PID emitted inside the jail root."""
    pid_file = posixpath.join(jailer_root, "firecracker.pid")
    return "sudo -n cat " + shlex.quote(pid_file)


def move_pid_to_cgroup_command(pid: int, cgroup_path: str) -> str:
    """Move a Firecracker process into an existing cgroup v2 path."""
    cgroup_procs = posixpath.join("/sys/fs/cgroup", cgroup_path.lstrip("/"), "cgroup.procs")
    return (
        "sudo -n sh -c "
        + shlex.quote(
            f"test -w {cgroup_procs} && printf '%s\\n' {pid} > {cgroup_procs}"
        )
    )


def cleanup_command(jailer: str, target_id: str, chroot_base: str) -> str:
    """Unmount and remove only this helper-created directory after its VMM is absent."""
    del jailer
    root, _ = target_paths(chroot_base, target_id)
    vm_path = root.rsplit("/root", 1)[0]
    return " && ".join([
        f"sudo -n umount -l {shlex.quote(root)} 2>/dev/null || true",
        f"sudo -n rm -rf {shlex.quote(vm_path)}",
    ])


def posix_path(value: str) -> str:
    """Reject Windows path conversion before a remote Linux command is built."""
    if not value.startswith("/") or ":" in value or "\\" in value:
        raise argparse.ArgumentTypeError("must be an absolute POSIX path")
    return value


def cgroup_path(value: str) -> str:
    """Accept only explicit absolute cgroup paths, including systemd-style names."""
    if not value.startswith("/") or "\\" in value:
        raise argparse.ArgumentTypeError("must be an absolute cgroup path")
    return value


def load_layout_manifest(path: Path) -> dict[str, Any]:
    """Load only a structured layout manifest; unknown documents never pass."""
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or not isinstance(data.get("layout"), dict):
        raise ValueError(f"layout manifest {path} has no layout object")
    return data


def layout_capture_endpoint() -> str:
    """Return Firecracker's aggregate config endpoint used for layout evidence."""
    return "/vm/config"


def capture_remote_manifest(client: Any, socket_path: str, jailer_root: str, snapshot_inputs: dict[str, Any], timeout: int) -> dict[str, Any]:
    """Collect the required Firecracker API evidence without inferring missing data."""
    responses: dict[str, Any] = {}
    for name, endpoint in (("instance", "/"), ("version", "/version"), ("vm_config", layout_capture_endpoint())):
        command = remote_command(client, api_get_command(socket_path, endpoint), timeout)
        responses[name] = {"command": command, "json": response_json(command)}
    config = responses["vm_config"]["json"]
    layout = normalize_layout(config, snapshot_inputs) if config is not None else {}
    return {
        "socket_path": socket_path,
        "jailer_root": jailer_root,
        "state": (responses["instance"]["json"] or {}).get("state"),
        "version": responses["version"]["json"],
        "responses": responses,
        "layout": layout,
    }


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--team-file", type=Path, required=True)
    parser.add_argument("--known-hosts", type=Path)
    parser.add_argument("--host", choices=sorted(HOST_PATTERNS), default="41-compute")
    parser.add_argument("--jailer", type=posix_path, required=True, help="absolute jailer binary path verified on the target host")
    parser.add_argument("--firecracker", type=posix_path, required=True, help="absolute Firecracker binary path verified on the target host")
    parser.add_argument("--target-id", default=DEFAULT_TARGET_ID)
    parser.add_argument("--chroot-base", type=posix_path, default=DEFAULT_CHROOT_BASE)
    parser.add_argument("--verify-existing", action="store_true", help="verify the named helper target without launching another instance")
    source_group = parser.add_mutually_exclusive_group()
    source_group.add_argument("--source-layout", type=Path, help="previous source layout manifest for comparison")
    source_group.add_argument("--source-socket", type=posix_path, help="source Firecracker API socket for live capture")
    parser.add_argument("--source-jailer-root", type=posix_path, help="source jailer root; required with --source-socket")
    parser.add_argument("--source-mem-file", type=posix_path, help="source jail-relative snapshot memory input")
    parser.add_argument("--source-state-file", type=posix_path, help="source jail-relative snapshot state input")
    parser.add_argument("--replay-layout", action="store_true", help="replay source machine/boot/drive/network/vsock layout onto the fresh target")
    parser.add_argument("--stage-restore-inputs", action="store_true", help="copy source memory/state inputs into the fresh target jail and verify them")
    parser.add_argument("--target-mem-file", type=posix_path, default="/tmp/fc-snapshot-pierce/memory", help="target jail-relative restore memory file")
    parser.add_argument("--target-state-file", type=posix_path, default="/tmp/fc-snapshot-pierce/state", help="target jail-relative restore state file")
    parser.add_argument("--launch-in-cgroup", type=cgroup_path, help="existing host cgroup path for the jailer and Firecracker to inherit before jailer forks")
    parser.add_argument("--move-firecracker-to-cgroup", type=cgroup_path, help="existing host cgroup path to join after the helper-created Firecracker PID is known")
    parser.add_argument("--cleanup", action="store_true", help="remove this helper-created target after verification")
    parser.add_argument("--connect-timeout", type=int, default=15)
    parser.add_argument("--command-timeout", type=int, default=30)
    parser.add_argument("--out", type=Path)
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv if argv is not None else sys.argv[1:])
    if args.source_socket and not args.source_jailer_root:
        raise SystemExit("--source-socket requires --source-jailer-root")
    if args.source_jailer_root and not args.source_socket:
        raise SystemExit("--source-jailer-root requires --source-socket")
    jailer_root, socket_path = target_paths(args.chroot_base, args.target_id)
    result: dict[str, Any] = {
        "schema_version": 1,
        "host": args.host,
        "target": {"id": args.target_id, "jailer_root": jailer_root, "socket_path": socket_path},
        "purpose": "pre-boot-target-only; no source-layout equivalence asserted; no snapshot/load sent",
    }
    try:
        hosts = parse_team_file(args.team_file, (args.host,))
        host_address, username, password = hosts[args.host]
        client = ssh_connect(host_address, username, password, args.connect_timeout, args.known_hosts)
    except Exception as exc:
        result.update(status="blocked", blocker_type="environment", error=redact(str(exc)))
    else:
        try:
            preflight_parts = [
                "sudo -n true",
                f"sudo -n test -x {shlex.quote(args.jailer)}",
                f"sudo -n test -x {shlex.quote(args.firecracker)}",
            ]
            if args.verify_existing:
                preflight_parts.append(f"sudo -n test -S {shlex.quote(socket_path)}")
            else:
                preflight_parts.append(f"sudo -n test ! -e {shlex.quote(jailer_root.rsplit('/root', 1)[0])}")
            preflight = remote_command(client, " && ".join(preflight_parts), args.command_timeout)
            result["preflight"] = preflight
            if not result_ok(preflight):
                result.update(status="blocked", blocker_type="environment", reason="restore-target-preflight-failed")
            else:
                if not args.verify_existing:
                    launched = remote_command(
                        client,
                        launch_command(
                            args.jailer,
                            args.firecracker,
                            args.target_id,
                            args.chroot_base,
                            args.launch_in_cgroup,
                        ),
                        args.command_timeout,
                    )
                    result["launch"] = launched
                    if not result_ok(launched):
                        result.update(status="failed", blocker_type="environment", reason="jailer-launch-failed")
                if result.get("status") != "failed":
                    firecracker_pid = remote_command(client, firecracker_pid_command(jailer_root), args.command_timeout)
                    result["firecracker_pid"] = firecracker_pid
                    if result_ok(firecracker_pid):
                        try:
                            pid = int(firecracker_pid.get("stdout", "").strip())
                        except ValueError:
                            result.update(status="failed", blocker_type="environment", reason="firecracker-pid-unparseable")
                        else:
                            if args.move_firecracker_to_cgroup:
                                result["cgroup_move"] = remote_command(
                                    client,
                                    move_pid_to_cgroup_command(pid, args.move_firecracker_to_cgroup),
                                    args.command_timeout,
                                )
                                if not result_ok(result["cgroup_move"]):
                                    result.update(status="failed", blocker_type="environment", reason="firecracker-cgroup-move-failed")
                    else:
                        result.update(status="failed", blocker_type="environment", reason="firecracker-pid-missing")
                    if result.get("status") != "failed":
                        socket_ready = remote_command(client, f"sudo -n test -S {shlex.quote(socket_path)}", args.command_timeout)
                        state = remote_command(client, state_command(socket_path), args.command_timeout)
                        result.update(socket_ready=socket_ready, state=state)
                        result["status"] = "ok" if result_ok(socket_ready) and has_not_started_response(state) else "failed"
                        if result["status"] != "ok":
                            result.update(blocker_type="environment", reason="target-not-observed-not-started")
                    if result.get("status") == "ok" and (args.source_layout or args.source_socket):
                        source_snapshot_inputs = {"memory_file": args.source_mem_file, "state_file": args.source_state_file}
                        source = load_layout_manifest(args.source_layout) if args.source_layout else capture_remote_manifest(
                            client, args.source_socket, args.source_jailer_root, source_snapshot_inputs, args.command_timeout
                        )
                        source_config = ((source.get("responses") or {}).get("vm_config") or {}).get("json") or {}
                        if args.replay_layout:
                            result["layout_replay"] = replay_target_config(client, socket_path, source_config, args.command_timeout)
                        staged_snapshot_inputs: dict[str, Any] = {}
                        if args.stage_restore_inputs:
                            if not args.source_mem_file or not args.source_state_file:
                                result["snapshot_staging"] = {
                                    "status": "failed",
                                    "reason": "source-snapshot-inputs-missing",
                                }
                            else:
                                target_host_mem = posixpath.join(jailer_root, args.target_mem_file.lstrip("/"))
                                target_host_state = posixpath.join(jailer_root, args.target_state_file.lstrip("/"))
                                result["snapshot_staging"] = stage_restore_inputs(
                                    client,
                                    args.source_mem_file,
                                    args.source_state_file,
                                    target_host_mem,
                                    target_host_state,
                                    args.command_timeout,
                                )
                                if result["snapshot_staging"]["status"] == "ok":
                                    staged_snapshot_inputs = {
                                        "memory_file": args.target_mem_file,
                                        "state_file": args.target_state_file,
                                    }
                        target = capture_remote_manifest(client, socket_path, jailer_root, staged_snapshot_inputs, args.command_timeout)
                        comparison = compare_layouts(source.get("layout", {}), target.get("layout", {}), target.get("state"))
                        positive = (
                            result.get("layout_replay", {}).get("status") == "ok"
                            and result.get("snapshot_staging", {}).get("status") == "ok"
                            and comparison.get("layout_match") is True
                        )
                        result.update(
                            source=source,
                            target=target,
                            comparison=comparison,
                            layout_match=comparison.get("layout_match"),
                            authorization=POSITIVE_LAYOUT_AUTHORIZATION if positive else NEGATIVE_ONLY_AUTHORIZATION,
                            purpose=(
                                "pre-boot-target with auditable layout replay and snapshot-input staging evidence; no snapshot/load sent"
                                if positive
                                else "pre-boot-target verification incomplete for restore authorization; no snapshot/load sent"
                            ),
                            status="ok" if positive else "blocked",
                            blocker_type=None if positive else "evidence",
                            reason="restore-layout-replay-proven" if positive else "target-layout-replay-or-snapshot-input-evidence-incomplete",
                        )
        finally:
            if args.cleanup:
                result["cleanup"] = remote_command(client, cleanup_command(args.jailer, args.target_id, args.chroot_base), args.command_timeout)
            client.close()

    rendered = json.dumps(result, indent=2, ensure_ascii=False) + "\n"
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(rendered, encoding="utf-8")
    print(rendered, end="")
    return 0 if result.get("status") == "ok" else 1


if __name__ == "__main__":
    raise SystemExit(main())
