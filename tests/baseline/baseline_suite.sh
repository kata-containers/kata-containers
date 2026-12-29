#!/usr/bin/env bash
# Yakuza Phase 2 baseline suite (FND-04 / FND-05).
#
# Records the behaviour of UNMODIFIED Kata Containers running a container
# inside a KVM guest, over the lifecycle surface that Phases 17-21 must
# re-run against each Rattle replacement (RW-01): create, start, exec,
# stop, delete, plus the refusal points named in README.md.
#
# This file is FROZEN as the baseline yardstick once its first recorded
# guest run lands (see README.md). Any change after that re-opens prior
# parity claims.
#
# Usage:
#   baseline_suite.sh [--dry-run] [--passes N]
#
#   --dry-run   No guest is started. Validates the suite's own structure
#               (pinned image, step table, timeouts) and reports the host
#               state it can see. This is the mode CI runs.
#   --passes N  Run the full guest cycle N times back to back
#               (FND-05's record is --passes 3). Default 1.
#
# Environment (defaults are the frozen baseline values):
#   BASELINE_RUNTIME   OCI runtime name registered for Kata. Default: kata
#   BASELINE_IMAGE     Pinned workload image. Default: the digest below.
#   BASELINE_POLICY_PROBES  "record" (default) reports the guest-agent
#               policy-refusal points as recorded expectations; "require"
#               fails the run if they cannot be probed.
#
# Determinism: the image is pinned by digest, the workload is `sleep`
# with a fixed argument, every step has a fixed timeout, and no step
# reaches the network after the one pinned image pull.
set -uo pipefail

BASELINE_RUNTIME="${BASELINE_RUNTIME:-kata}"
BASELINE_IMAGE="${BASELINE_IMAGE:-docker.io/library/alpine:3.22.1@sha256:4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1}"
BASELINE_POLICY_PROBES="${BASELINE_POLICY_PROBES:-record}"
CONTAINER="yakuza-baseline"
PULL_TIMEOUT_S=600
STEP_TIMEOUT_S=120
STOP_TIMEOUT_S=30
EXEC_MARKER="yakuza-baseline-ok"

DRY_RUN=0
PASSES=1
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    --passes) [[ $# -ge 2 ]] || { echo "--passes requires a value" >&2; exit 2; }; PASSES="$2"; shift ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

failures=0
step_no=0
ok()   { step_no=$((step_no+1)); echo "ok ${step_no} - $1"; }
bad()  { step_no=$((step_no+1)); echo "not ok ${step_no} - $1"; failures=$((failures+1)); }
skip() { step_no=$((step_no+1)); echo "ok ${step_no} - $1 # SKIP $2"; }
note() { echo "# $1"; }

# run_step <timeout-s> <cmd...> : 0 iff the command succeeds in time.
run_step() {
  local t="$1"; shift
  timeout --signal=TERM --kill-after=5s "${t}s" "$@"
}

# expect_refused <description> <timeout-s> <cmd...> : passes iff refused.
expect_refused() {
  local desc="$1"; local t="$2"; shift 2
  if run_step "${t}" "$@" >/dev/null 2>&1; then
    bad "${desc} (was accepted, must be refused)"
  else
    ok "${desc} (refused as required)"
  fi
}

dry_run() {
  note "dry-run: no guest will be started"
  # The pinned image must carry a digest; a bare tag is not a baseline.
  if [[ "${BASELINE_IMAGE}" =~ @sha256:[0-9a-f]{64}$ ]]; then
    ok "workload image is pinned by digest: ${BASELINE_IMAGE}"
  else
    bad "workload image is not pinned by digest: ${BASELINE_IMAGE}"
  fi
  local timeouts_ok=1
  for t in "${PULL_TIMEOUT_S}" "${STEP_TIMEOUT_S}" "${STOP_TIMEOUT_S}"; do
    [[ "${t}" =~ ^[0-9]+$ ]] || timeouts_ok=0
  done
  if [[ "${timeouts_ok}" -eq 1 ]]; then
    ok "all step timeouts are fixed numbers (pull ${PULL_TIMEOUT_S}s, step ${STEP_TIMEOUT_S}s, stop ${STOP_TIMEOUT_S}s)"
  else
    bad "a step timeout is not a fixed number (pull ${PULL_TIMEOUT_S}, step ${STEP_TIMEOUT_S}, stop ${STOP_TIMEOUT_S})"
  fi
  ok "passes is a positive integer: ${PASSES} (validated before dispatch)"
  if command -v docker >/dev/null 2>&1; then
    ok "docker CLI is present"
    local runtimes
    runtimes="$(docker info --format '{{json .Runtimes}}' 2>/dev/null || true)"
    if grep -q "\"${BASELINE_RUNTIME}\":" <<<"${runtimes}"; then
      ok "runtime '${BASELINE_RUNTIME}' is registered with the daemon"
    else
      skip "runtime '${BASELINE_RUNTIME}' is registered with the daemon" "not registered yet (D-C switch not run)"
    fi
  else
    skip "docker CLI is present" "docker not installed on this host"
  fi
  if [[ -e /dev/kvm ]]; then
    ok "/dev/kvm exists"
  else
    skip "/dev/kvm exists" "no KVM device on this host"
  fi
  note "guest cycle steps (per pass): pull, create, start, guest-proof, exec, refusal probes, policy points, stop, delete"
  note "dry-run complete: ${failures} failure(s)"
  [[ "${failures}" -eq 0 ]]
}

guest_pass() {
  local pass="$1"
  note "pass ${pass} of ${PASSES} (runtime=${BASELINE_RUNTIME} image=${BASELINE_IMAGE})"

  run_step "${STEP_TIMEOUT_S}" docker rm -f "${CONTAINER}" >/dev/null 2>&1 || true

  if run_step "${PULL_TIMEOUT_S}" docker pull "${BASELINE_IMAGE}" >/dev/null 2>&1; then
    ok "pull pinned image"
  else
    bad "pull pinned image"; return
  fi

  if run_step "${STEP_TIMEOUT_S}" docker create --runtime "${BASELINE_RUNTIME}" \
       --name "${CONTAINER}" "${BASELINE_IMAGE}" sleep 300 >/dev/null 2>&1; then
    ok "create container in a Kata sandbox"
  else
    bad "create container in a Kata sandbox"; return
  fi

  expect_refused "exec into a created (not started) container is refused" \
    "${STEP_TIMEOUT_S}" docker exec "${CONTAINER}" true
  expect_refused "create with a duplicate name is refused" \
    "${STEP_TIMEOUT_S}" docker create --runtime "${BASELINE_RUNTIME}" \
      --name "${CONTAINER}" "${BASELINE_IMAGE}" sleep 300

  if run_step "${STEP_TIMEOUT_S}" docker start "${CONTAINER}" >/dev/null 2>&1; then
    ok "start container (guest boots)"
  else
    bad "start container (guest boots)"
    run_step "${STEP_TIMEOUT_S}" docker rm -f "${CONTAINER}" >/dev/null 2>&1 || true
    return
  fi

  # FND-04 guest proof: the kernel inside is the Kata guest kernel, not
  # the host's. The two strings must differ.
  local guest_kernel host_kernel
  guest_kernel="$(run_step "${STEP_TIMEOUT_S}" docker exec "${CONTAINER}" uname -r 2>/dev/null || true)"
  host_kernel="$(uname -r)"
  if [[ -n "${guest_kernel}" && "${guest_kernel}" != "${host_kernel}" ]]; then
    ok "workload runs inside a KVM guest (guest kernel ${guest_kernel} != host ${host_kernel})"
  else
    bad "workload runs inside a KVM guest (guest kernel '${guest_kernel}' vs host '${host_kernel}')"
  fi

  local out
  out="$(run_step "${STEP_TIMEOUT_S}" docker exec "${CONTAINER}" echo "${EXEC_MARKER}" 2>/dev/null || true)"
  if [[ "${out}" == "${EXEC_MARKER}" ]]; then
    ok "exec runs a command in the guest"
  else
    bad "exec runs a command in the guest"
  fi

  expect_refused "delete of a running container (no force) is refused" \
    "${STEP_TIMEOUT_S}" docker rm "${CONTAINER}"
  expect_refused "run with an unregistered runtime is refused" \
    "${STEP_TIMEOUT_S}" docker run --rm --runtime yakuza-no-such-runtime "${BASELINE_IMAGE}" true

  # Guest-agent policy-refusal points (see README.md). On the unmodified
  # Kata baseline these are recorded expectations: the stock agent has no
  # Yakuza policy gate, so the probe reports the point and its stock
  # behaviour; a gated guest (Phases 6/18) must refuse outright.
  if [[ "${BASELINE_POLICY_PROBES}" == "require" ]]; then
    if run_step "${STEP_TIMEOUT_S}" docker exec "${CONTAINER}" sh -c 'command -v kata-agent-ctl' >/dev/null 2>&1; then
      expect_refused "guest agent refuses a policy change from inside the workload (SetPolicy)" \
        "${STEP_TIMEOUT_S}" docker exec "${CONTAINER}" kata-agent-ctl set-policy /dev/null
    else
      bad "guest-agent policy probe binary is present in the guest (the pinned stock image has none; require mode needs a gated guest image via BASELINE_IMAGE)"
    fi
  else
    skip "guest agent refuses a policy change from inside the workload (SetPolicy)" \
      "recorded expectation; stock Kata agent carries no policy gate (probed in gated guests, Phases 6/18)"
  fi

  if run_step "${STEP_TIMEOUT_S}" docker stop --timeout "${STOP_TIMEOUT_S}" "${CONTAINER}" >/dev/null 2>&1; then
    ok "stop container within ${STOP_TIMEOUT_S}s"
  else
    bad "stop container within ${STOP_TIMEOUT_S}s"
  fi

  expect_refused "exec into a stopped container is refused" \
    "${STEP_TIMEOUT_S}" docker exec "${CONTAINER}" true

  if run_step "${STEP_TIMEOUT_S}" docker rm "${CONTAINER}" >/dev/null 2>&1 \
     && ! run_step "${STEP_TIMEOUT_S}" docker inspect "${CONTAINER}" >/dev/null 2>&1; then
    ok "delete container"
  else
    bad "delete container"
  fi
}

# Configuration validation shared by both modes (FND-05 record runs must
# not be able to succeed on an unpinned image or a zero-pass invocation).
config_error=0
[[ "${BASELINE_IMAGE}" =~ @sha256:[0-9a-f]{64}$ ]] || { echo "BASELINE_IMAGE is not pinned by digest: ${BASELINE_IMAGE}" >&2; config_error=1; }
[[ "${PASSES}" =~ ^[1-9][0-9]*$ ]] || { echo "--passes must be a positive integer: ${PASSES}" >&2; config_error=1; }
[[ "${BASELINE_POLICY_PROBES}" == "record" || "${BASELINE_POLICY_PROBES}" == "require" ]] || { echo "BASELINE_POLICY_PROBES must be record or require: ${BASELINE_POLICY_PROBES}" >&2; config_error=1; }
[[ "${config_error}" -eq 0 ]] || exit 2

if [[ "${DRY_RUN}" -eq 1 ]]; then
  dry_run
  exit $?
fi

command -v docker >/dev/null 2>&1 || { echo "docker CLI not found" >&2; exit 2; }
runtimes_now="$(docker info --format '{{json .Runtimes}}' 2>/dev/null || true)"
grep -q "\"${BASELINE_RUNTIME}\":" <<<"${runtimes_now}" \
  || { echo "runtime '${BASELINE_RUNTIME}' is not registered; run the D-C switch first" >&2; exit 2; }

# Whatever happens from here (failure, interrupt, outer timeout), the
# fixed-name baseline container does not outlive the suite.
cleanup_container() {
  run_step "${STEP_TIMEOUT_S}" docker rm -f "${CONTAINER}" >/dev/null 2>&1 || true
}
trap cleanup_container EXIT

p=1
while [[ "${p}" -le "${PASSES}" ]]; do
  guest_pass "${p}"
  p=$((p+1))
done

note "baseline suite complete: ${PASSES} pass(es), ${failures} failure(s)"
[[ "${failures}" -eq 0 ]]
