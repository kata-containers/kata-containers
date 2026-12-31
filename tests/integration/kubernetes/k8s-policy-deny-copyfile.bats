#!/usr/bin/env bats
#
# Copyright (c) 2026 Microsoft Corporation
#
# SPDX-License-Identifier: Apache-2.0
#

load "${BATS_TEST_DIRNAME}/lib.sh"
load "${BATS_TEST_DIRNAME}/../../common.bash"
load "${BATS_TEST_DIRNAME}/tests_common.sh"

setup() {
	auto_generate_policy_enabled || skip "Auto-generated policy tests are disabled."
	[[ "${KATA_HYPERVISOR}" == "qemu-coco-dev-runtime-rs" &&
		"${KATA_TEST_GUEST_FILE_MOUNTS:-false}" == "true" ]] &&
		is_watchable_volume_image_runtime_class || skip "Requires the CoCo-dev guest mount canary."

	setup_common || die "setup_common failed"
	policy_settings_dir="$(create_tmp_policy_settings_dir "${pod_config_dir}")"
	configmap_yaml="${pod_config_dir}/configmap.yaml"
	pod_template="${pod_config_dir}/pod-configmap-volume.yaml"
	pod_yaml="${policy_settings_dir}/pod.yaml"
	pod_name="$(yq '.metadata.name' "${pod_template}")"
	configmap_name="$(yq '.metadata.name' "${configmap_yaml}")"

	kubectl create -f "${configmap_yaml}"
	cp "${pod_template}" "${pod_yaml}"
}

deny_copyfile() {
	local -r overlay="30-deny-copyfile-drop-in.json"
	info "Applying ${overlay} to this workload's policy"
	cp "${GENPOLICY_SETTINGS_DIR}/drop-in-examples/${overlay}" \
		"${policy_settings_dir}/genpolicy-settings.d/"
}

@test "CopyFile denial permits a pod using an EROFS ConfigMap" {
	local -a read_config=(sh -c "cat /etc/config/data-1")
	add_exec_to_policy_settings "${policy_settings_dir}" "${read_config[@]}"
	add_requests_to_policy_settings "${policy_settings_dir}" "ReadStreamRequest"
	deny_copyfile
	auto_generate_policy "${policy_settings_dir}" "${pod_yaml}" "${configmap_yaml}"

	kubectl create -f "${pod_yaml}"
	kubectl wait --for=condition=Ready --timeout="${timeout}" "pod/${pod_name}"
	grep_pod_exec_output "${pod_name}" "value-1" "${read_config[@]}"
}

@test "CopyFile denial blocks an emptyDir subPathExpr mount" {
	local -r original_pod_yaml="${policy_settings_dir}/pod-with-subpath.yaml"
	yq -i '
		.spec.volumes += [{"name": "scratch", "emptyDir": {}}] |
		.spec.containers[0].env += [{"name": "SUBDIR", "value": "cache"}] |
		.spec.containers[0].volumeMounts += [
			{"name": "scratch", "mountPath": "/scratch", "subPathExpr": "$(SUBDIR)"}
		]
	' "${pod_yaml}"
	cp "${pod_yaml}" "${original_pod_yaml}"

	auto_generate_policy "${policy_settings_dir}" "${pod_yaml}" "${configmap_yaml}"
	kubectl create -f "${pod_yaml}"
	kubectl wait --for=condition=Ready --timeout="${timeout}" "pod/${pod_name}"
	kubectl delete pod "${pod_name}" --wait=true --timeout="${timeout}"

	cp "${original_pod_yaml}" "${pod_yaml}"
	deny_copyfile
	auto_generate_policy "${policy_settings_dir}" "${pod_yaml}" "${configmap_yaml}"
	kubectl create -f "${pod_yaml}"
	wait_for_blocked_request "CopyFileRequest" "${pod_name}"
}

teardown() {
	if [[ -n "${pod_name:-}" ]]; then
		kubectl delete pod "${pod_name}" --ignore-not-found=true
	fi
	if [[ -n "${configmap_name:-}" ]]; then
		kubectl delete configmap "${configmap_name}" --ignore-not-found=true
	fi
	if [[ -n "${policy_settings_dir:-}" ]]; then
		delete_tmp_policy_settings_dir "${policy_settings_dir}"
	fi
	if [[ -n "${node:-}" ]]; then
		teardown_common "${node}" "${node_start_time:-}"
	fi
}
