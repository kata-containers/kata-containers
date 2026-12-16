#!/usr/bin/env bats
#
# Copyright (c) 2026 NVIDIA Corporation
#
# SPDX-License-Identifier: Apache-2.0
#

load "${BATS_TEST_DIRNAME}/lib.sh"
load "${BATS_TEST_DIRNAME}/../../common.bash"
load "${BATS_TEST_DIRNAME}/tests_common.sh"
load "${BATS_TEST_DIRNAME}/emptydir_common.sh"

export KATA_HYPERVISOR="${KATA_HYPERVISOR:-qemu}"

# Return the full mountinfo row whose field 5 is the tested mount point.
mountinfo_for_mountpoint() {
	pod_exec "${pod_name}" sh -c \
		"awk -v mp='${mountpoint}' '\$5 == mp {print; exit}' /proc/self/mountinfo"
}

# Return a field after the "-" separator: 1 = fs type, 2 = source, 3 = super options.
mountinfo_after_separator_field() {
	local field_offset="$1"

	pod_exec "${pod_name}" sh -c \
		"awk -v mp='${mountpoint}' '\$5 == mp {for (i = 1; i <= NF; i++) if (\$i == \"-\") {print \$(i + ${field_offset}); exit}}' /proc/self/mountinfo"
}

# Return field 6 mount options plus super options, which are three fields after "-".
mount_options() {
	pod_exec "${pod_name}" sh -c \
		"awk -v mp='${mountpoint}' '\$5 == mp {for (i = 1; i <= NF; i++) if (\$i == \"-\") {print \$6 \",\" \$(i + 3); exit}}' /proc/self/mountinfo"
}

host_disk_path() {
	echo "$(host_emptydir_volume_path)/disk.img"
}

host_kubelet_fs_bytes() {
	exec_host "${node}" "df -P -k '$(get_kubelet_data_dir)' | awk 'NR == 2 {print \$2 * 1024}'"
}

guest_block_device_name() {
	pod_exec "${pod_name}" sh -c \
		"src=\$(awk -v mp='${mountpoint}' '\$5 == mp {for (i = 1; i <= NF; i++) if (\$i == \"-\") {print \$(i + 2); exit}}' /proc/self/mountinfo); \
		echo \"\${src#/dev/}\""
}

guest_ext4_lifetime_write_kbytes() {
	local blk="$1"
	pod_exec "${pod_name}" sh -c "cat '/sys/fs/ext4/${blk}/lifetime_write_kbytes'"
}

add_genpolicy_emptydir_plain_option() {
	local settings_dir="$1"
	local option="$2"

	auto_generate_policy_enabled || return 0

	local drop_in_dir="${settings_dir}/genpolicy-settings.d"
	mkdir -p "${drop_in_dir}"
	local overrides_file="${drop_in_dir}/99-test-overrides.json"
	[[ -f "${overrides_file}" ]] || echo '[]' > "${overrides_file}"

	info "Appending ${option} to genpolicy emptyDir_plain.options in ${overrides_file}"
	jq --arg option "${option}" \
		'. + [{"op":"add","path":"/volumes/emptyDir_plain/options/-","value":$option}]' \
		"${overrides_file}" > "${overrides_file}.tmp" && mv "${overrides_file}.tmp" "${overrides_file}"
}

enable_noinit_itable_dropin() {
	local runtime_config_dropin_file="${BATS_FILE_TMPDIR}/99-k8s-plain-ephemeral-data-storage.toml"

	cat > "${runtime_config_dropin_file}" <<EOF
[runtime]
emptydir_mode = "block-plain"
emptydir_noinit_itable = true
EOF
	runtime_config_dropin="$(set_kata_runtime_config_dropin_file \
		"${node}" \
		"${runtime_config_dropin_file}")" || \
		skip "No Kata runtime config found for ${KATA_HYPERVISOR}"

	add_genpolicy_emptydir_plain_option "${policy_settings_dir}" "noinit_itable"
}

assert_noinit_itable_mounted() {
	local options

	options="$(mount_options)"
	info "mount options for ${mountpoint}: ${options}"
	[[ ",${options}," == *",noinit_itable,"* ]]
	! pod_evicted
}

run_discard_reclaim_test() {
	local expect_noinit_itable="${1:-false}"
	local allocated_after_delete
	local allocated_after_write
	local allocated_before
	local apparent_size
	local discard_max
	local disk_path
	local min_delta
	local options

	apply_emptydir_pod
	kubectl wait --for=condition=Ready --timeout="${timeout}" pod "${pod_name}"

	# Reclaim requires discard support in the guest and discard on the mount.
	discard_max="$(guest_discard_max_bytes | tr -d '\r\n')"
	[[ "${discard_max}" =~ ^[0-9]+$ ]] || discard_max=0
	(( discard_max > 0 )) || skip "Block device for ${mountpoint} does not advertise discard support"

	options="$(mount_options)"
	info "mount options for ${mountpoint}: ${options}"
	[[ ",${options}," == *",discard,"* ]]
	if [[ "${expect_noinit_itable}" == "true" ]]; then
		[[ ",${options}," == *",noinit_itable,"* ]]
	else
		[[ ",${options}," != *",noinit_itable,"* ]]
	fi

	# Track the sparse host disk image backing this emptyDir volume.
	disk_path="$(host_disk_path)"
	exec_host "${node}" "test -f '${disk_path}'" || die "Missing host disk image ${disk_path}"

	apparent_size="$(exec_host "${node}" "stat -c %s '${disk_path}'")"
	allocated_before="$(host_emptydir_allocated_bytes "${disk_path}")"
	info "host disk apparent size before write: ${apparent_size}"
	info "host disk allocated bytes before write: ${allocated_before}"
	(( allocated_before < apparent_size ))

	# Write enough data to force host allocation growth.
	pod_exec "${pod_name}" sh -c "dd if=/dev/zero of='${mountpoint}/discard-test.bin' bs=1M count=96 conv=fsync"
	exec_host "${node}" sync

	allocated_after_write="$(host_emptydir_allocated_bytes "${disk_path}")"
	info "host disk allocated bytes after write: ${allocated_after_write}"

	min_delta=$((32 * 1024 * 1024))
	(( allocated_after_write >= allocated_before + min_delta ))

	# Removing the guest file should discard blocks from the host image.
	wait_for_host_disk_reclaim() {
		allocated_after_delete="$(host_emptydir_allocated_bytes "${disk_path}")"
		info "host disk allocated bytes after delete: ${allocated_after_delete}"
		(( allocated_after_delete <= allocated_after_write - min_delta ))
	}

	pod_exec "${pod_name}" sh -c "rm -f '${mountpoint}/discard-test.bin' && sync"
	exec_host "${node}" sync

	waitForProcess "${wait_time}" "${sleep_time}" wait_for_host_disk_reclaim
}

guest_discard_max_bytes() {
	pod_exec "${pod_name}" sh -c \
		"src=\$(awk -v mp='${mountpoint}' '\$5 == mp {for (i = 1; i <= NF; i++) if (\$i == \"-\") {print \$(i + 2); exit}}' /proc/self/mountinfo); \
		blk=\${src#/dev/}; blk=\${blk##*/}; \
		if [ -e \"/sys/class/block/\${blk}/partition\" ]; then blk=\$(basename \"\$(readlink -f \"/sys/class/block/\${blk}/..\")\"); fi; \
		cat \"/sys/class/block/\${blk}/queue/discard_max_bytes\" 2>/dev/null || echo 0"
}

setup() {
	local runtime_config_dropin_file

	setup_common || die "setup_common failed"

	pod_name="plain-ephemeral-data-storage"
	volume_name="temp-plain"
	mountpoint="/mnt/temp-plain"
	yaml_template="${pod_config_dir}/pod-plain-ephemeral-data-storage.yaml.in"
	yaml_file="${pod_config_dir}/pod-plain-ephemeral-data-storage.yaml"

	RUNTIMECLASS="$(get_test_runtime_class)" envsubst "\${RUNTIMECLASS}" \
		< "${yaml_template}" > "${yaml_file}"

	runtime_config_dropin_file="${BATS_FILE_TMPDIR}/99-k8s-plain-ephemeral-data-storage.toml"
	cat > "${runtime_config_dropin_file}" <<EOF
[runtime]
emptydir_mode = "block-plain"
EOF
	runtime_config_dropin="$(set_kata_runtime_config_dropin_file \
		"${node}" \
		"${runtime_config_dropin_file}")" || \
		skip "No Kata runtime config found for ${KATA_HYPERVISOR}"

	if [[ "${PULL_TYPE:-default}" == "guest-pull" ]] && is_confidential_runtime_class "${KATA_HYPERVISOR}"; then
		set_metadata_annotation "${yaml_file}" \
			"io.containerd.cri.runtime-handler" \
			"$(get_test_runtime_class)"
	fi

	policy_settings_dir="$(create_tmp_policy_settings_dir "${pod_config_dir}")"
	set_genpolicy_emptydir_type "${policy_settings_dir}" "block-plain"
	allow_requests "${policy_settings_dir}" "ExecProcessRequest" "ReadStreamRequest"
}

@test "Plain ephemeral data storage" {
	apply_emptydir_pod
	kubectl wait --for=condition=Ready --timeout="${timeout}" pod "${pod_name}"

	# Verify that emptyDir is mounted as a plain ext4 block device.
	mountinfo="$(mountinfo_for_mountpoint)"
	info "mountinfo for ${mountpoint}: ${mountinfo}"
	[[ -n "${mountinfo}" ]]

	fs_type="$(mountinfo_after_separator_field 1)"
	source="$(mountinfo_after_separator_field 2)"
	info "mount source: ${source}"
	info "mount filesystem type: ${fs_type}"

	[[ "${fs_type}" == "ext4" ]]
	[[ "${source}" == /dev/* ]]
	[[ "${source}" != /dev/mapper/* ]]
	[[ "${source}" != "tmpfs" ]]

	options="$(mount_options)"
	info "mount options for ${mountpoint}: ${options}"
	[[ ",${options}," != *",noinit_itable,"* ]]

	[[ "$(pod_exec "${pod_name}" sh -c "echo foo > '${mountpoint}/foo.txt' && cat '${mountpoint}/foo.txt'")" == "foo" ]]
	pod_exec "${pod_name}" sh -c "dd if=/dev/zero of='${mountpoint}/blob' bs=1M count=32 && sync"
}

@test "Plain ephemeral data storage sizeLimit evicts pod" {
	# CRI-O does not report stats for kata (VM-based) sandboxes,
	# so kubelet cannot detect sizeLimit violations and never evicts the pod.
	[ "${CONTAINER_RUNTIME}" == "crio" ] && skip "sizeLimit eviction not supported: CRI-O omits kata pods from stats"
	run_emptydir_size_limit_eviction_test
}

@test "Plain ephemeral data storage discard reclaims host blocks" {
	run_discard_reclaim_test false
}

@test "Plain ephemeral data storage noinit_itable avoids idle inode table allocation" {
	local allocated_after_idle
	local allocated_after_write
	local allocated_initial
	local apparent_size
	local blk
	local disk_path
	local expected_itable_bytes
	local host_fs_bytes
	local lifetime_writes_after_idle
	local lifetime_writes_initial
	local max_idle_growth_bytes=$((4 * 1024 * 1024))
	local max_idle_write_kbytes=1024
	local max_write_growth_bytes=$((12 * 1024 * 1024))
	local options
	local size_limit_bytes
	local size_limit_mib

	enable_noinit_itable_dropin

	# Size sizeLimit below the ~0.078% (128 B / 163840 B) inode table that
	# ext4lazyinit allocates when noinit_itable is off, while staying above
	# mkfs baseline + the 4 MiB test write below.
	host_fs_bytes="$(host_kubelet_fs_bytes | tr -d '\r\n')"
	[[ "${host_fs_bytes}" =~ ^[0-9]+$ ]] || die "Invalid host filesystem size: ${host_fs_bytes}"
	size_limit_mib=$(( host_fs_bytes / 1920 / (1024 * 1024) ))
	if (( size_limit_mib < 16 )); then
		size_limit_mib=16
	fi
	size_limit_bytes=$(( size_limit_mib * 1024 * 1024 ))
	info "host filesystem size: ${host_fs_bytes} bytes, using sizeLimit: ${size_limit_mib}Mi"

	set_emptydir_size_limit "${size_limit_mib}Mi"
	apply_emptydir_pod
	kubectl wait --for=condition=Ready --timeout="${timeout}" pod "${pod_name}"

	options="$(mount_options)"
	info "mount options for ${mountpoint}: ${options}"
	[[ ",${options}," == *",noinit_itable,"* ]]

	disk_path="$(host_disk_path)"
	exec_host "${node}" "test -f '${disk_path}'" || die "Missing host disk image ${disk_path}"

	apparent_size="$(exec_host "${node}" "stat -c %s '${disk_path}'")"
	expected_itable_bytes=$(( apparent_size / 1280 ))
	allocated_initial="$(host_emptydir_allocated_bytes "${disk_path}")"
	blk="$(guest_block_device_name | tr -d '\r\n')"
	lifetime_writes_initial="$(guest_ext4_lifetime_write_kbytes "${blk}" | tr -d '\r\n')"
	info "host disk apparent size: ${apparent_size}, full inode table: ${expected_itable_bytes}, initial allocated: ${allocated_initial}, guest ext4 lifetime_write_kbytes: ${lifetime_writes_initial}"

	# Stay idle past kubelet's default 10s housekeeping interval: without
	# noinit_itable, ext4lazyinit writes hundreds of MiB to the block device
	# (observable via guest lifetime_write_kbytes even if the hypervisor punches
	# holes on WRITE_ZEROES, and via host disk.img allocation when it does not).
	sleep 15
	exec_host "${node}" sync

	allocated_after_idle="$(host_emptydir_allocated_bytes "${disk_path}")"
	lifetime_writes_after_idle="$(guest_ext4_lifetime_write_kbytes "${blk}" | tr -d '\r\n')"
	info "after 15s idle: host disk allocated=${allocated_after_idle}, guest ext4 lifetime_write_kbytes=${lifetime_writes_after_idle}"
	(( allocated_after_idle <= allocated_initial + max_idle_growth_bytes ))
	(( lifetime_writes_after_idle <= lifetime_writes_initial + max_idle_write_kbytes ))
	(( allocated_after_idle < size_limit_bytes ))
	if (( expected_itable_bytes > 24 * 1024 * 1024 )); then
		(( allocated_after_idle < expected_itable_bytes ))
	fi
	! pod_evicted

	# Writing data and creating files allocates only those data blocks and
	# touched inode blocks, keeping allocation below sizeLimit without eviction.
	pod_exec "${pod_name}" sh -c \
		"set -e; dd if=/dev/zero of='${mountpoint}/payload.bin' bs=1M count=4 conv=fsync; \
		i=0; while [ \"\$i\" -lt 256 ]; do : > '${mountpoint}/f-'\"\$i\"; i=\$((i + 1)); done; sync"
	exec_host "${node}" sync

	allocated_after_write="$(host_emptydir_allocated_bytes "${disk_path}")"
	info "host disk allocated bytes after 4MiB + 256 files: ${allocated_after_write}"
	(( allocated_after_write >= allocated_after_idle + 2 * 1024 * 1024 ))
	(( allocated_after_write <= allocated_after_idle + max_write_growth_bytes ))
	(( allocated_after_write < size_limit_bytes ))

	sleep 15
	! pod_evicted
}

@test "Plain ephemeral data storage noinit_itable sizeLimit evicts pod" {
	[ "${CONTAINER_RUNTIME}" == "crio" ] && skip "sizeLimit eviction not supported: CRI-O omits kata pods from stats"
	enable_noinit_itable_dropin
	run_emptydir_size_limit_eviction_test assert_noinit_itable_mounted
}

@test "Plain ephemeral data storage noinit_itable discard reclaims host blocks" {
	enable_noinit_itable_dropin
	run_discard_reclaim_test true
}

teardown() {
	echo "=== Plain ephemeral data storage pod describe ==="
	kubectl describe pod "${pod_name:-plain-ephemeral-data-storage}" || true

	echo "=== Plain ephemeral data storage pod logs ==="
	kubectl logs "${pod_name:-plain-ephemeral-data-storage}" || true

	# Always restore the Kata config (no-op if no drop-in was applied).
	remove_kata_runtime_config_dropin_file "${node}" "${runtime_config_dropin:-}" || true

	delete_tmp_policy_settings_dir "${policy_settings_dir:-}"

	[[ -f "${yaml_file:-}" ]] && kubectl delete -f "${yaml_file}" --ignore-not-found=true

	print_node_journal_since_test_start "${node}" "${node_start_time:-}" "${BATS_TEST_COMPLETED:-}"
}
