#!/usr/bin/env python3
"""Run direct-Firecracker snapshot piercing PoCs on an approved 41 host.

PoC-1 always runs in pause -> save -> resume order. PoC-2 is fail-closed for
an explicitly supplied fresh Firecracker instance: the current tool lane does
not yet replay the target layout or stage independently evidenced restore inputs,
so it never sends load-snapshot. All remote actions use Paramiko.
"""

from __future__ import annotations

import argparse
import json
import posixpath
import shlex
import sys
import time
from pathlib import Path
from typing import Any

try:
    from probe_41_firecracker import HOST_PATTERNS, parse_team_file, redact, ssh_connect, ssh_run
except ImportError as exc:  # pragma: no cover - supports direct script invocation only
    raise SystemExit(f"cannot import probe helpers: {exc}") from exc


DEFAULT_MEM_FILE = "/tmp/fc-snapshot-pierce/memory"
DEFAULT_STATE_FILE = "/tmp/fc-snapshot-pierce/state"
REQUIRED_LAYOUT_FIELDS = (
    "machine_config",
    "boot_source",
    "drives",
    "network_interfaces",
    "vsock",
    "snapshot_inputs",
)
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
    except Exception as exc:  # Paramiko exceptions have several distinct concrete classes
        return {
            "command": command,
            "rc": None,
            "stdout": "",
            "stderr": redact(str(exc)),
            "duration_ms": round((time.monotonic() - started) * 1000),
            "transport_error": True,
        }


def host_snapshot_path(jailer_root: str, jailed_path: str) -> str:
    """Map an absolute jail-relative snapshot path to its host-side location."""
    return posixpath.join(jailer_root, jailed_path.lstrip("/"))


def snapshot_file_check_command(memory_file: str, state_file: str, use_sudo: bool) -> str:
    """Check root-owned snapshot files with the same privilege as their producer."""
    prefix = "sudo -n " if use_sudo else ""
    quoted_memory = shlex.quote(memory_file)
    quoted_state = shlex.quote(state_file)
    return (
        f"{prefix}test -s {quoted_memory} && {prefix}test -s {quoted_state} && "
        f"{prefix}stat -c '%n size=%s mode=%a owner=%U:%G' {quoted_memory} {quoted_state}"
    )


def firecracker_instance_state(output: str) -> str | None:
    """Extract Firecracker's state from the direct tool output without guessing."""
    for line in output.splitlines():
        if "instance state:" not in line:
            continue
        _, payload = line.split("instance state:", 1)
        try:
            state = json.loads(payload.strip()).get("state")
        except json.JSONDecodeError:
            return None
        return state if isinstance(state, str) else None
    return None


def is_unbooted_firecracker_state(state: str | None) -> bool:
    """Only Firecracker's explicit pre-start state satisfies the PoC-2 guardrail."""
    return state == "Not started"


def tool_command(args: argparse.Namespace, socket: str, jailer_root: str, operation: str, mem_file: str, state_file: str, memory_mib: int | None = None) -> str:
    parts = [args.tool, "-socket", socket, "-jailer-root", jailer_root, "-op", operation]
    if operation in {"save", "restore"}:
        parts.extend(["-mem-file", mem_file, "-state-file", state_file])
    if operation == "save":
        parts.extend(["-mem-size-mb", str(memory_mib or args.memory_mib)])
    command = shell_join(parts)
    return f"sudo -n {command}" if args.use_sudo else command


def result_ok(result: dict[str, Any]) -> bool:
    return result.get("rc") == 0


def classify_failure(result: dict[str, Any], default: str = "environment") -> str:
    if result.get("transport_error"):
        return "environment"

    output = f"{result.get('stdout', '')}\n{result.get('stderr', '')}".lower()
    runtime_markers = (
        "http_status=",
        "status code",
        "load-snapshot",
        "create-snapshot",
        "vm state",
        "operation not supported",
        "not supported",
        "invalid request",
        "invalid state",
    )
    if any(marker in output for marker in runtime_markers):
        return "runtime"

    return default


def require_fresh_metadata(args: argparse.Namespace) -> None:
    if not args.restore_socket or not args.restore_jailer_root:
        return
    if not args.restore_confirm_fresh:
        raise ValueError("explicit restore target requires --restore-confirm-fresh")
    if not args.restore_confirm_unbooted:
        raise ValueError("explicit restore target requires --restore-confirm-unbooted")
    if not args.restore_confirm_matching_layout:
        raise ValueError("explicit restore target requires --restore-confirm-matching-layout")


def load_restore_layout_report(path: Path | None) -> dict[str, Any] | None:
    """Load a preparer report without treating an arbitrary JSON file as evidence."""
    if path is None:
        return None
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError("restore layout report must be a JSON object")
    return data


def validate_restore_layout_report(report: dict[str, Any] | None, source: dict[str, Any], restore_socket: str, restore_jailer_root: str) -> dict[str, Any]:
    """Authorize PoC-2 only with auditable, conclusive preparer evidence."""
    if report is None:
        return {"allowed": False, "reason": "restore-layout-report-missing"}
    if report.get("layout_match") is not True:
        return {"allowed": False, "reason": "restore-layout-not-conclusive"}
    report_source = report.get("source")
    report_target = report.get("target")
    comparison = report.get("comparison")
    if not all(isinstance(value, dict) for value in (report_source, report_target, comparison)):
        return {"allowed": False, "reason": "restore-layout-report-not-auditable"}
    if report.get("authorization") != POSITIVE_LAYOUT_AUTHORIZATION:
        return {"allowed": False, "reason": "restore-layout-replay-not-proven"}
    field_evidence = comparison.get("field_evidence")
    if not isinstance(field_evidence, list):
        return {"allowed": False, "reason": "restore-layout-field-evidence-missing"}
    evidence_by_field: dict[str, bool] = {}
    for entry in field_evidence:
        if not isinstance(entry, dict) or not isinstance(entry.get("field"), str) or entry.get("field") in evidence_by_field:
            return {"allowed": False, "reason": "restore-layout-field-evidence-invalid"}
        evidence_by_field[entry["field"]] = entry.get("match") is True
    if set(evidence_by_field) != set(REQUIRED_LAYOUT_FIELDS) or not all(evidence_by_field.values()):
        return {"allowed": False, "reason": "restore-layout-field-evidence-incomplete-or-mismatched"}
    if report_source.get("socket_path") != source.get("socket_path") or report_source.get("jailer_root") != source.get("jailer_root"):
        return {"allowed": False, "reason": "restore-layout-source-identity-mismatch"}
    if report_target.get("socket_path") != restore_socket or report_target.get("jailer_root") != restore_jailer_root:
        return {"allowed": False, "reason": "restore-layout-target-identity-mismatch"}
    if report_target.get("state") != "Not started":
        return {"allowed": False, "reason": "restore-layout-target-not-unbooted"}
    if report_source["socket_path"] == report_target["socket_path"]:
        return {"allowed": False, "reason": "restore-layout-target-not-distinct"}
    snapshot_staging = report.get("snapshot_staging")
    if not isinstance(snapshot_staging, dict) or snapshot_staging.get("status") != "ok":
        return {"allowed": False, "reason": "restore-layout-snapshot-staging-not-proven"}
    return {
        "allowed": True,
        "reason": "restore-layout-replay-proven",
        "evidence_complete": True,
        "report": report,
    }


def prepare_remote_tool(client: Any, args: argparse.Namespace) -> dict[str, Any]:
    """Use a prebuilt tool, upload one, or build inside an explicitly supplied Kata checkout."""
    preflight = remote_command(client, f"test -x {shlex.quote(args.tool)}", args.command_timeout)
    if result_ok(preflight):
        return {"status": "ok", "method": "prebuilt", "evidence": [preflight]}

    evidence = [preflight]
    if args.local_tool:
        try:
            with client.open_sftp() as sftp:
                sftp.put(str(args.local_tool), args.tool)
            chmod = remote_command(client, f"chmod 0755 {shlex.quote(args.tool)}", args.command_timeout)
            evidence.append(chmod)
            if result_ok(chmod):
                return {"status": "ok", "method": "uploaded", "evidence": evidence}
        except Exception as exc:
            evidence.append({"command": "sftp.put(local tool)", "rc": None, "stdout": "", "stderr": redact(str(exc))})

    if args.kata_repo:
        build_command = " && ".join(
            [
                f"cd {shlex.quote(args.kata_repo)}",
                "command -v go >/dev/null",
                f"go build -o {shlex.quote(args.tool)} ./src/runtime/cmd/fc-snapshot-tool",
                f"test -x {shlex.quote(args.tool)}",
            ]
        )
        build = remote_command(client, build_command, args.command_timeout)
        evidence.append(build)
        if result_ok(build):
            return {"status": "ok", "method": "built-remote", "evidence": evidence}

    return {
        "status": "blocked",
        "blocker_type": "environment",
        "reason": "fc-snapshot-tool-unavailable",
        "remediation": "supply --local-tool or --kata-repo containing the Kata checkout and Go toolchain",
        "evidence": evidence,
    }


def pause_save_resume(client: Any, target: dict[str, Any], args: argparse.Namespace) -> dict[str, Any]:
    """Execute PoC-1 and always try to resume after a successful pause."""
    socket = target["socket_path"]
    jailer_root = target["jailer_root"]
    memory_mib = target.get("memory_mib") or args.memory_mib
    host_mem_file = host_snapshot_path(jailer_root, args.mem_file)
    host_state_file = host_snapshot_path(jailer_root, args.state_file)
    evidence: list[dict[str, Any]] = []

    initial = remote_command(client, tool_command(args, socket, jailer_root, "state", args.mem_file, args.state_file), args.command_timeout)
    evidence.append(initial)
    pause = remote_command(client, tool_command(args, socket, jailer_root, "pause", args.mem_file, args.state_file), args.command_timeout)
    evidence.append(pause)
    if not result_ok(pause):
        return {
            "phase": "pause-save-resume",
            "status": "failed",
            "blocker_type": classify_failure(pause),
            "snapshot_paths": {"jailed_memory": args.mem_file, "jailed_state": args.state_file, "host_memory": host_mem_file, "host_state": host_state_file},
            "commands": evidence,
        }

    host_snapshot_dir = posixpath.dirname(host_mem_file)
    mkdir = remote_command(client, f"sudo -n mkdir -p {shlex.quote(host_snapshot_dir)}" if args.use_sudo else f"mkdir -p {shlex.quote(host_snapshot_dir)}", args.command_timeout)
    evidence.append(mkdir)
    save = remote_command(client, tool_command(args, socket, jailer_root, "save", args.mem_file, args.state_file, memory_mib), args.command_timeout) if result_ok(mkdir) else {"command": "save skipped", "rc": None, "stdout": "", "stderr": "snapshot directory setup failed"}
    evidence.append(save)
    resume = remote_command(client, tool_command(args, socket, jailer_root, "resume", args.mem_file, args.state_file), args.command_timeout)
    evidence.append(resume)

    artifact_check = {"command": "artifact check skipped", "rc": None, "stdout": "", "stderr": "save did not succeed"}
    if result_ok(save):
        artifact_check = remote_command(
            client,
            snapshot_file_check_command(host_mem_file, host_state_file, args.use_sudo),
            args.command_timeout,
        )
    evidence.append(artifact_check)
    status = "ok" if result_ok(save) and result_ok(resume) and result_ok(artifact_check) else "failed"
    failed = next((entry for entry in (mkdir, save, resume, artifact_check) if not result_ok(entry)), save)
    return {
        "phase": "pause-save-resume",
        "status": status,
        "blocker_type": None if status == "ok" else classify_failure(failed),
        "snapshot_paths": {"jailed_memory": args.mem_file, "jailed_state": args.state_file, "host_memory": host_mem_file, "host_state": host_state_file},
        "commands": evidence,
    }


def stage_snapshot_for_restore(client: Any, source_paths: dict[str, str], args: argparse.Namespace) -> dict[str, Any]:
    restore_host_mem = host_snapshot_path(args.restore_jailer_root, args.restore_mem_file)
    restore_host_state = host_snapshot_path(args.restore_jailer_root, args.restore_state_file)
    restore_dir = posixpath.dirname(restore_host_mem)
    commands = [
        remote_command(client, f"sudo -n mkdir -p {shlex.quote(restore_dir)}" if args.use_sudo else f"mkdir -p {shlex.quote(restore_dir)}", args.command_timeout),
        remote_command(
            client,
            (f"sudo -n cp {shlex.quote(source_paths['host_memory'])} {shlex.quote(restore_host_mem)} && "
             f"sudo -n cp {shlex.quote(source_paths['host_state'])} {shlex.quote(restore_host_state)}")
            if args.use_sudo
            else (f"cp {shlex.quote(source_paths['host_memory'])} {shlex.quote(restore_host_mem)} && "
                  f"cp {shlex.quote(source_paths['host_state'])} {shlex.quote(restore_host_state)}"),
            args.command_timeout,
        ),
        remote_command(
            client,
            snapshot_file_check_command(restore_host_mem, restore_host_state, args.use_sudo),
            args.command_timeout,
        ),
    ]
    status = "ok" if all(result_ok(command) for command in commands) else "failed"
    return {
        "status": status,
        "paths": {
            "jailed_memory": args.restore_mem_file,
            "jailed_state": args.restore_state_file,
            "host_memory": restore_host_mem,
            "host_state": restore_host_state,
        },
        "commands": commands,
    }


def restore_attempt(client: Any, source_target: dict[str, Any], args: argparse.Namespace, poc1: dict[str, Any]) -> dict[str, Any]:
    """Execute PoC-2 only when a caller proves a distinct fresh target exists."""
    if poc1.get("status") != "ok":
        return {"phase": "restore", "status": "blocked", "blocker_type": "environment", "reason": "poc1-snapshot-not-available"}
    if not args.restore_socket or not args.restore_jailer_root:
        return {
            "phase": "restore",
            "status": "blocked",
            "blocker_type": "runtime",
            "reason": "no-fresh-firecracker-instance-for-load-snapshot",
            "detail": "direct restore needs a separately created, not-yet-booted Firecracker instance with matching device layout",
        }
    if args.restore_socket == source_target["socket_path"]:
        return {
            "phase": "restore",
            "status": "blocked",
            "blocker_type": "runtime",
            "reason": "restore-target-must-not-be-source-instance",
        }
    layout_gate = validate_restore_layout_report(
        args.restore_layout_report, source_target, args.restore_socket, args.restore_jailer_root
    )
    if not layout_gate["allowed"]:
        return {
            "phase": "restore",
            "status": "blocked",
            "blocker_type": "evidence",
            "reason": layout_gate["reason"],
            "layout_gate": layout_gate,
        }

    staging = stage_snapshot_for_restore(client, poc1["snapshot_paths"], args)
    evidence = {"layout_gate": layout_gate, "snapshot_staging": staging}
    if staging["status"] != "ok":
        return {
            "phase": "restore",
            "status": "failed",
            "blocker_type": "environment",
            "reason": "restore-snapshot-staging-failed",
            **evidence,
        }

    restore = remote_command(
        client,
        tool_command(
            args,
            args.restore_socket,
            args.restore_jailer_root,
            "restore",
            args.restore_mem_file,
            args.restore_state_file,
        ),
        args.command_timeout,
    )
    state_after = remote_command(
        client,
        tool_command(
            args,
            args.restore_socket,
            args.restore_jailer_root,
            "state",
            args.restore_mem_file,
            args.restore_state_file,
        ),
        args.command_timeout,
    )
    status = "ok" if result_ok(restore) else "failed"
    return {
        "phase": "restore",
        "status": status,
        "blocker_type": None if status == "ok" else classify_failure(restore, default="runtime"),
        "reason": "load-snapshot-succeeded" if status == "ok" else "load-snapshot-failed",
        "restore_command": restore,
        "state_after_restore": state_after,
        **evidence,
    }


def load_probe_target(args: argparse.Namespace) -> dict[str, Any]:
    report = json.loads(args.probe_json.read_text(encoding="utf-8"))
    candidates = [target for target in report.get("targets", []) if target.get("socket_path") and target.get("jailer_root")]
    if not candidates:
        raise ValueError("probe JSON contains no Firecracker target with socket and jailer root")
    return candidates[0]


def target_host_key(target: dict[str, Any], args: argparse.Namespace) -> str:
    if args.host:
        return args.host
    target_host = target.get("host")
    for host_key, (address, _, _) in HOST_PATTERNS.items():
        if target_host == address:
            return host_key
    raise ValueError(f"target host {target_host!r} is not one of the approved 41 hosts")


def select_target(args: argparse.Namespace) -> tuple[dict[str, Any], str]:
    if args.socket or args.jailer_root:
        if not (args.socket and args.jailer_root):
            raise ValueError("--socket and --jailer-root must be supplied together")
        if not args.host:
            raise ValueError("explicit --socket/--jailer-root usage also requires --host")
        return ({"socket_path": args.socket, "jailer_root": args.jailer_root, "memory_mib": args.memory_mib, "host": args.host_address}, args.host)
    if not args.probe_json:
        raise ValueError("provide --probe-json or both --socket and --jailer-root")
    target = load_probe_target(args)
    return target, target_host_key(target, args)


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--team-file", type=Path, required=True, help="approved .aios-team.txt source; credentials are never emitted")
    parser.add_argument("--known-hosts", type=Path, help="OpenSSH known_hosts file containing the approved host keys")
    parser.add_argument("--host", choices=sorted(HOST_PATTERNS), help="approved host credential to use; defaults to probe target host when --probe-json is used")
    parser.add_argument("--probe-json", type=Path, help="redacted JSON produced by probe_41_firecracker.py")
    parser.add_argument("--socket", help="source Firecracker API socket; alternative to --probe-json")
    parser.add_argument("--jailer-root", help="source jailer root; alternative to --probe-json")
    parser.add_argument("--host-address", help="evidence-only override when using explicit target inputs")
    parser.add_argument("--restore-socket", help="distinct fresh Firecracker socket for PoC-2")
    parser.add_argument("--restore-jailer-root", help="jailer root corresponding to --restore-socket")
    parser.add_argument("--restore-layout-report", type=Path, help="structured layout comparison report from prepare_fc_restore_target.py")
    parser.add_argument("--restore-mem-file", default=DEFAULT_MEM_FILE, help="restore-target jail-relative snapshot memory file")
    parser.add_argument("--restore-state-file", default=DEFAULT_STATE_FILE, help="restore-target jail-relative snapshot state file")
    parser.add_argument("--restore-confirm-fresh", action="store_true", help="confirm the restore target is a fresh Firecracker instance created for this attempt")
    parser.add_argument("--restore-confirm-unbooted", action="store_true", help="confirm the restore target has not booted a guest before load-snapshot")
    parser.add_argument("--restore-confirm-matching-layout", action="store_true", help="confirm the restore target uses the same device/kernel layout as the source snapshot")
    parser.add_argument("--tool", default="/tmp/fc-snapshot-tool", help="remote fc-snapshot-tool path")
    parser.add_argument("--local-tool", type=Path, help="local prebuilt fc-snapshot-tool to upload if remote tool is absent")
    parser.add_argument("--kata-repo", help="remote Kata checkout used to build the direct tool if necessary")
    parser.add_argument("--mem-file", default=DEFAULT_MEM_FILE, help="source jail-relative snapshot memory file")
    parser.add_argument("--state-file", default=DEFAULT_STATE_FILE, help="source jail-relative snapshot state file")
    parser.add_argument("--memory-mib", type=int, default=2048, help="fallback memory size when probe cannot determine it")
    parser.add_argument("--out", type=Path, help="write structured, redacted JSON to this path")
    parser.add_argument("--connect-timeout", type=int, default=15)
    parser.add_argument("--command-timeout", type=int, default=180)
    parser.add_argument("--use-sudo", action=argparse.BooleanOptionalAction, default=True, help="run tool and file setup through non-interactive sudo (default: enabled)")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv if argv is not None else sys.argv[1:])
    try:
        require_fresh_metadata(args)
        args.restore_layout_report = load_restore_layout_report(args.restore_layout_report)
        target, host_key = select_target(args)
        hosts = parse_team_file(args.team_file)
        host_address, username, password = hosts[host_key]
    except (OSError, ValueError, json.JSONDecodeError) as exc:
        print(json.dumps({"schema_version": 1, "status": "invalid-input", "error": str(exc)}), file=sys.stderr)
        return 2

    result: dict[str, Any] = {"schema_version": 1, "target": target, "host": host_key}
    try:
        client = ssh_connect(host_address, username, password, args.connect_timeout, args.known_hosts)
    except Exception as exc:
        result.update(status="blocked", blocker_type="environment", reason="ssh-connect-failed", error=redact(str(exc)))
    else:
        try:
            tool = prepare_remote_tool(client, args)
            result["tool_preparation"] = tool
            if tool["status"] != "ok":
                result.update(status="blocked", poc1={"phase": "pause-save-resume", "status": "blocked", "blocker_type": "environment", "reason": "fc-snapshot-tool-unavailable"}, poc2={"phase": "restore", "status": "blocked", "blocker_type": "environment", "reason": "poc1-not-run"})
            else:
                poc1 = pause_save_resume(client, target, args)
                poc2 = restore_attempt(client, target, args, poc1)
                result.update(
                    poc1=poc1,
                    poc2=poc2,
                    summary={"poc1_ok": poc1["status"] == "ok", "poc2_ok": poc2["status"] == "ok"},
                )
        finally:
            client.close()

    rendered = json.dumps(result, indent=2, ensure_ascii=False) + "\n"
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(rendered, encoding="utf-8")
    print(rendered, end="")
    return 0 if result.get("summary", {}).get("poc1_ok") else 1


if __name__ == "__main__":
    raise SystemExit(main())
