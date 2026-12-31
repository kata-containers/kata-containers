#!/usr/bin/env python3
"""Discover Firecracker snapshot targets on the approved 41 hosts.

This tool deliberately uses Paramiko instead of an interactive ssh client. It
never serializes credentials: the JSON report contains only host inventory and
redacted command evidence.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import time
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

try:
    import paramiko
except ImportError as exc:  # pragma: no cover - exercised by a user's Python environment
    raise SystemExit("paramiko is required: pip install paramiko") from exc


DISCOVERY_CMD = r"""
set -u
printf '%s\n' '=== HOSTNAME ==='
hostname || true
printf '%s\n' '=== FIRECRACKER_PROCESSES ==='
ps -eo pid=,args= | grep -E '[f]irecracker|[j]ailer' | grep -v 'bash -c set -u' || true
printf '%s\n' '=== SUDO_DISCOVERY ==='
if sudo -n true 2>/dev/null; then printf '%s\n' 'available'; else printf '%s\n' 'unavailable'; fi
printf '%s\n' '=== FIRECRACKER_SOCKETS_UNPRIVILEGED ==='
find /run/vc/firecracker -type s -name firecracker.socket 2>/dev/null || true
printf '%s\n' '=== FIRECRACKER_SOCKETS_PRIVILEGED ==='
sudo -n find /run/vc/firecracker -type s -name firecracker.socket 2>/dev/null || true
printf '%s\n' '=== FIRECRACKER_DIRECTORIES_UNPRIVILEGED ==='
find /run/vc/firecracker -maxdepth 4 -type d 2>/dev/null || true
printf '%s\n' '=== FIRECRACKER_DIRECTORIES_PRIVILEGED ==='
sudo -n find /run/vc/firecracker -maxdepth 4 -type d 2>/dev/null || true
printf '%s\n' '=== CONTAINERS ==='
sudo -n ctr -n k8s.io containers list 2>&1 || true
printf '%s\n' '=== TASKS ==='
sudo -n ctr -n k8s.io tasks list 2>&1 || true
""".strip()

HOST_PATTERNS = {
    "41-main": ("10.50.6.41", "bocloud", r"10\.50\.6\.41机器\s*账号密码bocloud/([^\s]+)"),
    "41-compute": ("10.50.6.6", "bocloud", r"10\.50\.6\.6\s+bocloud/([^\s]+)"),
}
SENSITIVE_NAME_RE = r"(?:password|passwd|token|authorization|secret|apikey|api-key|access-key|secret-key)"
SENSITIVE_PATTERNS = (
    re.compile(rf"(?i)\b({SENSITIVE_NAME_RE})\s*[:=]\s*\S+"),
    re.compile(rf"(?i)(--{SENSITIVE_NAME_RE})\s+(\S+)"),
    re.compile(rf"(?i)(--{SENSITIVE_NAME_RE}=)(\S+)"),
    re.compile(r"(?i)bearer\s+[A-Za-z0-9._~+/-]+"),
)


@dataclass(frozen=True)
class FirecrackerTarget:
    """A candidate direct-Firecracker target, without confidential data."""

    host: str
    sandbox_hint: str
    fc_pid: int | None
    socket_path: str
    jailer_root: str
    memory_mib: int | None


def redact(value: str) -> str:
    """Remove common credential forms before persisting remote command output."""
    redacted = value
    for pattern in SENSITIVE_PATTERNS:
        if pattern.pattern.lower().startswith("(?i)bearer"):
            redacted = pattern.sub("Bearer <redacted>", redacted)
            continue
        redacted = pattern.sub(
            lambda match: f"{match.group(1)} <redacted>" if match.lastindex and match.lastindex >= 2 and not match.group(1).endswith("=") else f"{match.group(1)}<redacted>",
            redacted,
        )
    return redacted


def extract_password(text: str, pattern: str) -> str:
    match = re.search(pattern, text)
    if not match:
        raise ValueError(f"approved credential pattern not found: {pattern}")
    return match.group(1)


def parse_team_file(team_path: Path) -> dict[str, tuple[str, str, str]]:
    """Read only the two approved 41 credentials from the supplied team file."""
    text = team_path.read_text(encoding="utf-8", errors="replace")
    return {
        name: (address, username, extract_password(text, password_pattern))
        for name, (address, username, password_pattern) in HOST_PATTERNS.items()
    }


def ssh_connect(host: str, username: str, password: str, timeout: int, known_hosts: Path | None = None) -> paramiko.SSHClient:
    client = paramiko.SSHClient()
    if known_hosts:
        client.load_host_keys(str(known_hosts))
    else:
        client.load_system_host_keys()
    client.set_missing_host_key_policy(paramiko.RejectPolicy())
    client.connect(
        hostname=host,
        username=username,
        password=password,
        timeout=timeout,
        banner_timeout=timeout,
        auth_timeout=timeout,
        look_for_keys=False,
        allow_agent=False,
    )
    return client


def ssh_run(client: paramiko.SSHClient, cmd: str, timeout: int = 120) -> tuple[int, str, str]:
    """Execute one non-interactive remote shell command and wait for its result."""
    stdin, stdout, stderr = client.exec_command(cmd, timeout=timeout)
    stdin.close()
    rc = stdout.channel.recv_exit_status()
    return (
        rc,
        stdout.read().decode("utf-8", "replace"),
        stderr.read().decode("utf-8", "replace"),
    )


def command_result(client: paramiko.SSHClient, command: str, timeout: int) -> dict[str, Any]:
    started = time.monotonic()
    rc, stdout, stderr = ssh_run(client, command, timeout)
    return {
        "command": command,
        "rc": rc,
        "stdout": redact(stdout),
        "stderr": redact(stderr),
        "duration_ms": round((time.monotonic() - started) * 1000),
    }


def section(output: str, name: str) -> str:
    marker = f"=== {name} ==="
    if marker not in output:
        return ""
    return output.split(marker, 1)[1].split("=== ", 1)[0].strip()


def jailer_root_for_socket(socket_path: str) -> str | None:
    marker = "/root/"
    if marker not in socket_path:
        return None
    prefix, _ = socket_path.split(marker, 1)
    return prefix + "/root"


def process_details(process_output: str, sandbox_hint: str) -> tuple[int | None, int | None]:
    """Best-effort process association; absence is evidence, not a hard failure."""
    fallback: tuple[int | None, int | None] = (None, None)
    for line in process_output.splitlines():
        match = re.match(r"\s*(\d+)\s+(.*)", line)
        if not match or "firecracker" not in match.group(2):
            continue
        args = match.group(2)
        memory_match = re.search(r"--mem-size(?:-mib)?[=\s]+(\d+)", args)
        details = (int(match.group(1)), int(memory_match.group(1)) if memory_match else None)
        if sandbox_hint and sandbox_hint in args:
            return details
        if fallback == (None, None):
            fallback = details
    return fallback


def paths_in_section(discovery_output: str, name: str) -> set[str]:
    return {line.strip() for line in section(discovery_output, name).splitlines() if line.strip().startswith("/")}


def discovery_access_summary(discovery_output: str) -> dict[str, Any]:
    """Describe whether target absence is genuine or caused by permissions."""
    unprivileged_sockets = paths_in_section(discovery_output, "FIRECRACKER_SOCKETS_UNPRIVILEGED")
    privileged_sockets = paths_in_section(discovery_output, "FIRECRACKER_SOCKETS_PRIVILEGED")
    sudo_available = section(discovery_output, "SUDO_DISCOVERY") == "available"
    if privileged_sockets and not unprivileged_sockets:
        visibility = "visible-with-sudo-only"
    elif privileged_sockets:
        visibility = "visible-without-sudo"
    elif sudo_available:
        visibility = "absent-after-sudo-discovery"
    else:
        visibility = "unknown-sudo-unavailable"
    return {
        "sudo_available": sudo_available,
        "unprivileged_socket_count": len(unprivileged_sockets),
        "privileged_socket_count": len(privileged_sockets),
        "socket_visibility": visibility,
    }


def find_firecracker_targets(host: str, discovery_output: str) -> list[FirecrackerTarget]:
    processes = section(discovery_output, "FIRECRACKER_PROCESSES")
    sockets = paths_in_section(discovery_output, "FIRECRACKER_SOCKETS_PRIVILEGED")
    targets: list[FirecrackerTarget] = []
    for socket_path in sorted(sockets):
        jailer_root = jailer_root_for_socket(socket_path)
        if jailer_root is None:
            continue
        sandbox_hint = jailer_root.removeprefix("/run/vc/firecracker/").removesuffix("/root")
        pid, memory_mib = process_details(processes, sandbox_hint)
        targets.append(FirecrackerTarget(host, sandbox_hint, pid, socket_path, jailer_root, memory_mib))
    return targets


def probe_environment(
    hosts: dict[str, tuple[str, str, str]],
    selected_hosts: list[str],
    connect_timeout: int,
    command_timeout: int,
    known_hosts: Path | None,
) -> dict[str, Any]:
    host_results: list[dict[str, Any]] = []
    targets: list[FirecrackerTarget] = []
    for name in selected_hosts:
        address, username, password = hosts[name]
        item: dict[str, Any] = {"name": name, "host": address, "status": "unreachable"}
        try:
            client = ssh_connect(address, username, password, connect_timeout, known_hosts)
        except (OSError, paramiko.SSHException) as exc:
            item["blocker_type"] = "environment"
            item["error"] = redact(str(exc))
            host_results.append(item)
            continue
        try:
            evidence = command_result(client, DISCOVERY_CMD, command_timeout)
            item["discovery"] = evidence
            if evidence["rc"] != 0:
                item.update(status="probe-failed", blocker_type="environment")
            else:
                item["status"] = "reachable"
                item["discovery_access"] = discovery_access_summary(evidence["stdout"])
                discovered = find_firecracker_targets(address, evidence["stdout"])
                targets.extend(discovered)
                item["target_count"] = len(discovered)
        except (OSError, paramiko.SSHException) as exc:
            item.update(status="probe-failed", blocker_type="environment", error=redact(str(exc)))
        finally:
            client.close()
        host_results.append(item)
    return {"schema_version": 1, "hosts": host_results, "targets": [asdict(target) for target in targets]}


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--team-file", type=Path, required=True, help="approved .aios-team.txt source; credentials are never emitted")
    parser.add_argument("--known-hosts", type=Path, help="OpenSSH known_hosts file containing the approved host keys")
    parser.add_argument("--host", choices=sorted(HOST_PATTERNS), action="append", help="host key to probe; repeatable (default: both approved 41 hosts)")
    parser.add_argument("--out", type=Path, help="write structured, redacted JSON to this path")
    parser.add_argument("--connect-timeout", type=int, default=15)
    parser.add_argument("--command-timeout", type=int, default=120)
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv if argv is not None else sys.argv[1:])
    try:
        hosts = parse_team_file(args.team_file)
    except (OSError, ValueError) as exc:
        print(json.dumps({"schema_version": 1, "status": "invalid-input", "error": str(exc)}), file=sys.stderr)
        return 2
    report = probe_environment(hosts, args.host or list(HOST_PATTERNS), args.connect_timeout, args.command_timeout, args.known_hosts)
    rendered = json.dumps(report, indent=2, ensure_ascii=False) + "\n"
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(rendered, encoding="utf-8")
    print(rendered, end="")
    return 0 if any(host["status"] == "reachable" for host in report["hosts"]) else 1


if __name__ == "__main__":
    raise SystemExit(main())
