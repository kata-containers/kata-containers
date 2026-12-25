#!/bin/bash
#
# Copyright (c) 2026 The Kata Containers Authors
#
# SPDX-License-Identifier: Apache-2.0
#
#
# End-to-end test for SPDK vhost-user-blk direct volumes. Each iteration writes
# 32 MiB, reads it back from a new VM, verifies the backing image, and waits for
# the vhost-user session to disappear before deleting the SPDK controller.

[[ -n "${DEBUG:-}" ]] && set -x
set -o errexit
set -o nounset
set -o pipefail

this_dir="$(dirname "$(readlink -f "$0")")"
KATA_HYPERVISOR="${KATA_HYPERVISOR:-clh-runtime-rs}"
requested_runtime="${RUNTIME:-}"
# shellcheck source=/dev/null
source "${this_dir}/../../common.bash"
[[ "${KATA_HYPERVISOR}" == "clh-runtime-rs" ]] ||
	die "this test requires KATA_HYPERVISOR=clh-runtime-rs"
RUNTIME="${requested_runtime:-io.containerd.kata-${KATA_HYPERVISOR}.v2}"

SPDK_DIR="${SPDK_DIR:-/opt/spdk}"
if [[ -z "${SPDK_TARGET:-}" ]]; then
	if [[ -x "${SPDK_DIR}/build/bin/vhost" ]]; then
		SPDK_TARGET="${SPDK_DIR}/build/bin/vhost"
	else
		SPDK_TARGET="${SPDK_DIR}/build/bin/spdk_tgt"
	fi
fi
ITERATIONS="${ITERATIONS:-5}"
IMAGE="${IMAGE:-quay.io/prometheus/busybox:latest}"
KATA_CTL="${KATA_CTL:-kata-ctl}"
CONTAINERD_ADDRESS="${CONTAINERD_ADDRESS:-}"
CTR_RUN_ARGS="${CTR_RUN_ARGS:-}"
KATA_CONFIG_PATH="${KATA_CONFIG_PATH:-}"
DATA_SIZE=$((32 * 1024 * 1024))
GUEST_MEMORY_MB="${GUEST_MEMORY_MB:-2048}"
SPDK_MEMORY_MB="${SPDK_MEMORY_MB:-512}"
HOTPLUG_TIMEOUT_ANNOTATION="io.katacontainers.config.hypervisor.kernel_params=agent.hotplug_timeout=30"
WRITE_CMD='cp /input/data /volume/data && sync && sha256sum /volume/data'
READ_CMD='sha256sum /volume/data'

[[ "${ITERATIONS}" =~ ^[1-9][0-9]*$ ]] || die "ITERATIONS must be a positive integer"
[[ -x "${SPDK_TARGET}" ]] || die "SPDK target not found: ${SPDK_TARGET}"

ctr=(ctr)
[[ -n "${CONTAINERD_ADDRESS}" ]] && ctr+=(--address "${CONTAINERD_ADDRESS}")

work_dir=""
spdk_pid=""
volume=""
controller=""
bdev=""
dropin=""
nr_hugepages=""
active_containers=()
workload_output=""
journal_since=""

function rpc() {
	sudo "${SPDK_DIR}/scripts/rpc.py" -s "${work_dir}/spdk.sock" "$@"
}

function cleanup() {
	local rc=$?
	local container

	for container in "${active_containers[@]}"; do
		sudo "${ctr[@]}" tasks kill -s SIGKILL "${container}" >/dev/null 2>&1 || true
		sudo "${ctr[@]}" tasks rm -f "${container}" >/dev/null 2>&1 || true
		sudo "${ctr[@]}" containers delete "${container}" >/dev/null 2>&1 || true
	done
	[[ -n "${volume}" ]] && sudo "${KATA_CTL}" direct-volume remove "${volume}" >/dev/null 2>&1 || true
	if [[ -n "${spdk_pid}" ]]; then
		[[ "${rc}" -ne 0 && -f "${work_dir}/spdk.log" ]] && sudo tail -n 50 "${work_dir}/spdk.log"
		sudo kill "${spdk_pid}" 2>/dev/null || true
		wait "${spdk_pid}" 2>/dev/null || true
	fi
	[[ -n "${work_dir}" ]] && sudo rm -rf "${work_dir}"
	[[ -n "${dropin}" ]] && sudo rm -f "${dropin}"
	[[ -n "${nr_hugepages}" ]] && echo "${nr_hugepages}" | sudo tee /proc/sys/vm/nr_hugepages >/dev/null
	return "${rc}"
}

function reserve_hugepages() {
	local page_kb need free

	page_kb="$(awk '/^Hugepagesize/ {print $2}' /proc/meminfo)"
	[[ "${page_kb}" =~ ^[1-9][0-9]*$ ]] || die "could not determine the hugepage size"
	# Keep 32 MiB of headroom, rounded up to whole pages.
	need=$((((GUEST_MEMORY_MB + SPDK_MEMORY_MB) * 1024 + 32 * 1024 + page_kb - 1) / page_kb))
	free="$(awk '/^HugePages_Free/ {print $2}' /proc/meminfo)"
	[[ "${free}" -ge "${need}" ]] && return
	nr_hugepages="$(cat /proc/sys/vm/nr_hugepages)"
	echo $((nr_hugepages + need - free)) | sudo tee /proc/sys/vm/nr_hugepages >/dev/null
	free="$(awk '/^HugePages_Free/ {print $2}' /proc/meminfo)"
	[[ "${free}" -ge "${need}" ]] || die "${need} free huge pages are needed, the host has ${free}"
}

function check_hugepages_mount() {
	[[ "$(stat -f -c %T /dev/hugepages 2>/dev/null)" == "hugetlbfs" ]] ||
		die "/dev/hugepages must be a hugetlbfs mount: sudo mount -t hugetlbfs none /dev/hugepages"
}

function enable_guest_hugepages() {
	local hypervisor="${KATA_HYPERVISOR%-runtime-rs}"
	local config_path

	[[ -n "${KATA_CONFIG_PATH}" ]] || die "set KATA_CONFIG_PATH to the Kata configuration used by ${RUNTIME}"
	# The runtime canonicalizes its config path before loading config.d.
	config_path="$(readlink -f "${KATA_CONFIG_PATH}")"
	dropin="$(dirname "${config_path}")/config.d/90-spdk-vhost-user-blk-test.toml"
	sudo mkdir -p "$(dirname "${dropin}")"
	printf '[hypervisor.%s]\nenable_hugepages = true\nhugepage_type = "hugetlbfs"\nlog_level = "info"\ndefault_memory = %d\n' \
		"${hypervisor}" "${GUEST_MEMORY_MB}" | sudo tee "${dropin}" >/dev/null
}

function start_spdk() {
	# shellcheck disable=SC2024
	sudo "${SPDK_TARGET}" -S "${work_dir}" -m 0x1 -s "${SPDK_MEMORY_MB}" \
		-r "${work_dir}/spdk.sock" >"${work_dir}/spdk.log" 2>&1 &
	spdk_pid=$!

	waitForProcess 30 1 "rpc spdk_get_version >/dev/null 2>&1" ||
		die "the SPDK vhost target did not start"
}

function controller_sessions() {
	local sessions
	sessions="$(rpc vhost_get_controllers -n "$1" | jq '.[0].sessions | length')" || return 1
	[[ "${sessions}" =~ ^[0-9]+$ ]] || return 1
	printf '%s\n' "${sessions}"
}

function controller_has_no_sessions() {
	local sessions
	sessions="$(controller_sessions "$1")" || return 1
	[[ "${sessions}" -eq 0 ]]
}

# A standalone container's VM shuts down right after the container exits, which
# closes the SPDK session even if hot-unplug failed. Assert on the runtime's own
# removal log for this workload instead: it is emitted only after
# vm.remove-device and the vm.info removal wait succeed.
function expect_vhost_blk_removal() {
	local name="$1"
	local count deadline
	deadline=$((SECONDS + 10))
	while ((SECONDS < deadline)); do
		count="$(journalctl -t kata --no-pager -o cat --since "@${journal_since}" \
			SOURCE="${name}" 2>/dev/null | grep -c "vhost-user-blk device removed" || true)"
		if [[ "${count}" -ge 1 ]]; then
			return 0
		fi
		sleep 0.2
	done
	die "${name}: the runtime did not log vhost-user-blk device removal"
}

function run_workload() {
	local volume_type="$1"
	local name="$2"
	local cmd="$3"
	local rc=0

	active_containers+=("${name}")
	workload_output="${work_dir}/${name}.out"
	# shellcheck disable=SC2086,SC2024
	sudo timeout --kill-after=10s 300 "${ctr[@]}" run --rm --runtime "${RUNTIME}" ${CTR_RUN_ARGS} \
		--annotation "${HOTPLUG_TIMEOUT_ANNOTATION}" \
		--mount "type=${volume_type},src=${volume},dst=/volume,options=rbind:rw" \
		--mount "type=bind,src=${work_dir}/input,dst=/input,options=rbind:ro" \
		"${IMAGE}" "${name}" sh -c "${cmd}" >"${workload_output}" 2>&1 || rc=$?
	return "${rc}"
}

function check_workload() {
	local volume_type="$1"
	local name="$2"
	local cmd="$3"
	local label="$4"
	local out

	if ! run_workload "${volume_type}" "${name}" "${cmd}"; then
		die "${label} failed: $(cat "${workload_output}")"
	fi
	out="$(cat "${workload_output}")"
	[[ "${out}" == "${expected_sha}  /volume/data" ]] ||
		die "${label} saw '${out}', expected SHA-256 ${expected_sha}"
}

function add_volume() {
	local volume_type="$1"
	local device="$2"

	volume="/run/kata-spdk-test/volume-${volume_type}-${RANDOM}"
	sudo mkdir -p "${volume}"
	sudo "${KATA_CTL}" direct-volume add "${volume}" \
		"{\"volume-type\":\"${volume_type}\",\"device\":\"${device}\",\"fstype\":\"ext4\",\"metadata\":{}}"
}

function remove_volume() {
	sudo "${KATA_CTL}" direct-volume remove "${volume}"
	sudo rmdir "${volume}"
	volume=""
}

function new_image() {
	local image="$1"

	sudo truncate -s 1G "${image}"
	sudo mkfs.ext4 -q -F "${image}"
}

function test_spdk_volume() {
	local iteration="$1"
	local image="${work_dir}/disk${iteration}.img"
	local sha

	info "spdkvol iteration ${iteration}/${ITERATIONS}"

	new_image "${image}"
	bdev="aio${iteration}"
	controller="vhost-blk${iteration}"
	rpc bdev_aio_create "${image}" "${bdev}" 512 >/dev/null
	rpc vhost_create_blk_controller "${controller}" "${bdev}" >/dev/null
	add_volume spdkvol "${work_dir}/${controller}"

	check_workload spdkvol "spdk-writer-${iteration}" "${WRITE_CMD}" "the writer"
	expect_vhost_blk_removal "spdk-writer-${iteration}"
	check_workload spdkvol "spdk-reader-${iteration}" "${READ_CMD}" "the new-VM reader"
	expect_vhost_blk_removal "spdk-reader-${iteration}"

	waitForProcess 10 1 "controller_has_no_sessions ${controller}" ||
		die "a VM is still connected to ${controller}"
	rpc vhost_delete_controller "${controller}"
	rpc bdev_aio_delete "${bdev}"
	remove_volume

	sha="$(sudo debugfs -R "cat /data" "${image}" 2>/dev/null | sha256sum | cut -d' ' -f1)"
	[[ "${sha}" == "${expected_sha}" ]] ||
		die "the backing image holds SHA-256 '${sha}', expected ${expected_sha}"

	sudo rm -f "${image}"
	info "spdkvol iteration ${iteration}: SHA-256 ${expected_sha} verified from a new VM and the backing image"
}

function test_directvol_control() {
	local image="${work_dir}/directvol.img"

	info "directvol control"
	new_image "${image}"
	add_volume directvol "${image}"
	check_workload directvol directvol-control "${WRITE_CMD}" "the directvol control"
	remove_volume
	sudo rm -f "${image}"
}

function main() {
	trap cleanup EXIT

	work_dir="$(mktemp -d /tmp/kata-spdk-vhost-user-blk.XXXXXX)"
	mkdir -p "${work_dir}/input"
	head -c "${DATA_SIZE}" /dev/zero |
		openssl enc -aes-256-ctr -nosalt -K "$(printf '%064d' 0)" -iv "$(printf '%032d' 0)" \
			>"${work_dir}/input/data"
	expected_sha="$(sha256sum "${work_dir}/input/data" | cut -d' ' -f1)"

	command -v journalctl >/dev/null 2>&1 ||
		die "journalctl is required to verify hot-unplug removal logs"
	journalctl -t kata -n 0 --no-pager >/dev/null 2>&1 ||
		die "cannot read the systemd journal; run with journal access (for example via sudo)"
	journal_since="$(date +%s)"

	sudo "${ctr[@]}" image pull "${IMAGE}" >/dev/null
	enable_guest_hugepages
	check_hugepages_mount
	reserve_hugepages
	start_spdk

	local i
	for ((i = 1; i <= ITERATIONS; i++)); do
		test_spdk_volume "${i}"
	done

	test_directvol_control
	info "all ${ITERATIONS} spdkvol iterations passed"
}

main "$@"
