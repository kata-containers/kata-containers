#!/bin/bash
# Copyright (c) 2021, 2022 IBM Corporation
# Copyright (c) 2022, 2023 Red Hat
#
# SPDX-License-Identifier: Apache-2.0
#
# This provides generic functions to use in the tests.
#
set -euo pipefail

wait_time=60
sleep_time=3

# Stop test-owned controllers before removing pods, otherwise they recreate them.
# Foreground deletion waits for dependent ReplicaSets, Jobs and Pods as well.
k8s_delete_test_controllers() {
	kubectl delete deployments,replicasets,statefulsets,daemonsets,replicationcontrollers,jobs,cronjobs \
		-l katacontainers.io/test-resource=true --ignore-not-found \
		--cascade=foreground --wait=true --timeout="${timeout:-90s}" || return 1
	kubectl delete services -l katacontainers.io/test-resource=true \
		--ignore-not-found --wait=true --timeout="${timeout:-90s}"
}

# Delete all pods if any exist, otherwise just return
#
k8s_delete_all_pods_if_any_exists() {
	[[ -z "$(kubectl get --no-headers pods)" ]] || \
		kubectl delete --all pods
}

# Wait until the pod is not 'Ready'. Fail if it hits the timeout.
#
# Parameters:
#	$1 - the sandbox ID
#	$2 - wait time in seconds. Defaults to 120. (optional)
#
k8s_wait_pod_be_ready() {
	local pod_name="$1"
	local wait_time="${2:-120}"

	kubectl wait --timeout="${wait_time}s" --for=condition=ready "pods/${pod_name}"
}

# Create a pod with a given number of retries if an output includes a timeout.
#
# Parameters:
#	$1 - the pod configuration file.
#
retry_kubectl_apply() {
    local file_path="${1}"
    local retries=5
    local delay=5
    local attempt=1
    local func_name="${FUNCNAME[0]}"

    while true; do
        output=$(kubectl apply -f "${file_path}" 2>&1) || true
        echo ""
        echo "${func_name}: Attempt ${attempt}/${retries}"
        echo "${output}"

        if grep -iq "timed out" <<< "${output}"; then
            if [[ "${attempt}" -ge "${retries}" ]]; then
                echo "${func_name}: Max ${retries} retries reached. Failed due to timeout."
                return 1
            fi
            echo "${func_name}: Timeout encountered, retrying in ${delay} seconds..."
            sleep "${delay}"
            attempt=$((attempt + 1))
            continue
        fi

        if grep -iq "error" <<< "${output}"; then
            echo "${func_name}: Error detected in kubectl output. Aborting."
            return 1
        fi

        echo "${func_name}: Resource created successfully."
        return 0
    done
}

# Create a pod and wait it be ready, otherwise fail.
#
# Parameters:
#	$1 - the pod configuration file.
#	$2 - wait time in seconds. Defaults to 120. (optional)
#
k8s_create_pod() {
	local config_file="$1"
	local wait_time="${2:-120}"
	local pod_name=""

	if [[ ! -f "${config_file}" ]]; then
		echo "Pod config file '${config_file}' does not exist"
		return 1
	fi

	retry_kubectl_apply "${config_file}"
	if ! pod_name=$(kubectl get pods -o jsonpath='{.items..metadata.name}'); then
		echo "Failed to create the pod"
		return 1
	fi

	if ! k8s_wait_pod_be_ready "${pod_name}" "${wait_time}"; then
		# TODO: run this command for debugging. Maybe it should be
		#       guarded by DEBUG=true?
		kubectl get pods "${pod_name}"
		kubectl describe pod "${pod_name}"
		return 1
	fi
}

# Creates a debugger pod if one doesn't already exist.
#
# Parameters:
#	$1 - the node name
#
create_debugger_pod() {
	local node="$1"
	local pod_name
	pod_name="custom-node-debugger-$(echo -n "${node}" | sha1sum | cut -c1-7)"

	# Reuse an existing node debugger pod, unless it predates hostPID: a
	# persistent cluster can keep one from an earlier run.
	if [[ "$(kubectl get pod -n kube-system "${pod_name}" -o jsonpath='{.spec.hostPID}' 2>/dev/null)" != "true" ]]; then
		kubectl delete pod -n kube-system "${pod_name}" --ignore-not-found=true --wait=true > /dev/null
		POD_NAME="${pod_name}" NODE_NAME="${node}" envsubst < runtimeclass_workloads/custom-node-debugger.yaml | \
			kubectl apply -n kube-system -f - > /dev/null
		# Wait for the newly created pod to be ready
		kubectl wait pod -n kube-system --timeout="30s" --for=condition=ready "${pod_name}" > /dev/null
	fi

	echo "${pod_name}"
}

# Copies a file into the host filesystem.
#
# Parameters:
#	$1 - source file path on the client
#   $2 - node
#   $3 - destination path on the node
#
copy_file_to_host() {
	local source="$1"
	local node="$2"
	local destination="$3"

	debugger_pod="$(create_debugger_pod "${node}")"
	kubectl cp -n kube-system "${source}" "${debugger_pod}:/host/${destination}"
}

# Runs a command in the host filesystem.
#
# Parameters:
#	$1 - the node name
#
exec_host() {
	local node="$1"
	# Validate the node
	if ! kubectl get node "${node}" > /dev/null 2>&1; then
		die "A given node ${node} is not valid"
	fi

	local command="${*:2}"
	local pod_name
	pod_name="$(create_debugger_pod "${node}")"

	# Execute the command and capture the output
	# We're trailing the `\r` here due to: https://github.com/kata-containers/kata-containers/issues/8051
	# tl;dr: When testing with CRI-O we're facing the following error:
	# ```
	# (from function `exec_host' in file tests_common.sh, line 51,
	# in test file k8s-file-volume.bats, line 25)
	# `exec_host "echo "$file_body" > $tmp_file"' failed with status 127
	# [bats-exec-test:38] INFO: k8s configured to use runtimeclass
	# bash: line 1: $'\r': command not found
	# ```
	kubectl exec -qi -n kube-system "${pod_name}" -- chroot /host bash -c "${command}" | tr -d '\r'
}

get_cri_runtime_endpoint() {
	if [[ "${CONTAINER_RUNTIME:-containerd}" == "crio" ]]; then
		echo "unix:///run/crio/crio.sock"
		return
	fi

	case "${KUBERNETES:-}" in
		k3s|rke2) echo "unix:///run/k3s/containerd/containerd.sock" ;;
		k0s) echo "unix:///run/k0s/containerd.sock" ;;
		microk8s) echo "unix:///var/snap/microk8s/common/run/containerd.sock" ;;
		*) echo "unix:///run/containerd/containerd.sock" ;;
	esac
}

# Return the sandbox id of a pod, as the container runtime knows it. For Kata
# that is also the id the shim, the guest and kata-ctl go by.
#
# Only ready sandboxes count: a pod name can be reused once the pod that had it
# is gone, and the runtime remembers the dead sandbox for a while afterwards.
#
# Parameters:
#	$1 - pod name in the current Kubernetes namespace
get_pod_sandbox_id() {
	local pod_name="$1"
	local node
	local namespace
	local crictl
	local runtime_endpoint

	node="$(kubectl get pod "${pod_name}" -o jsonpath='{.spec.nodeName}')"
	[[ -n "${node}" ]] || die "No node found for pod ${pod_name}"
	namespace="$(kubectl get pod "${pod_name}" -o jsonpath='{.metadata.namespace}')" || return 1
	[[ -n "${namespace}" ]] || die "No namespace found for pod ${pod_name}"
	# k3s carries crictl in its own binary, which is all a node has when k3s
	# was installed without its symlinks.
	crictl="$(exec_host "${node}" "if command -v crictl >/dev/null; then echo crictl; \
		elif command -v k3s >/dev/null; then echo 'k3s crictl'; fi")"
	[[ -n "${crictl}" ]] || die "crictl is required on Kubernetes node ${node}"

	# A pod of the same name in another namespace must not be picked up, and
	# crictl takes both filters as unanchored regular expressions.
	runtime_endpoint="$(get_cri_runtime_endpoint)"
	exec_host "${node}" \
		"${crictl} --runtime-endpoint ${runtime_endpoint} \
		pods --name \"^${pod_name}\$\" --namespace \"^${namespace}\$\" --state ready -q | head -1"
}

# Return the VMM PID for a running pod.
#
# Parameters:
#	$1 - pod name in the current Kubernetes namespace
get_vmm_pid_for_pod() {
	local pod_name="$1"
	local node
	local sandbox_id
	local vmm_pattern
	local vmm_pid

	# shellcheck disable=SC2154 # supplied by the Kubernetes test environment
	case "${KATA_HYPERVISOR}" in
		qemu*) vmm_pattern="[q]emu" ;;
		clh*) vmm_pattern="[c]loud-hypervisor" ;;
		*)
			die "VMM PID lookup is only tested for QEMU and Cloud Hypervisor"
			;;
	esac

	sandbox_id="$(get_pod_sandbox_id "${pod_name}")"
	[[ -n "${sandbox_id}" ]] || die "No sandbox ID found for pod ${pod_name}"

	node="$(kubectl get pod "${pod_name}" -o jsonpath='{.spec.nodeName}')"
	[[ -n "${node}" ]] || die "No node found for pod ${pod_name}"

	vmm_pid="$(exec_host "${node}" \
		"pgrep -f \"${vmm_pattern}.*${sandbox_id}\" | head -1")"
	[[ -n "${vmm_pid}" ]] || die "No VMM PID found for sandbox ${sandbox_id}"

	echo "${vmm_pid}"
}

# Check the logged messages on host have a given message.
#
# Parameters:
#	$1 - the k8s worker node name
#	$2 - the syslog identifier as in journalctl's -t option
#	$3 - only logs since date/time (%Y-%m-%d %H:%M:%S)
#	$4 - the message
#
assert_logs_contain() {
	local node="$1"
	local log_id="$2"
	local datetime="$3"
	local message="$4"

	# Note: with image-rs we get more than the default 1000 lines of logs
	exec_host "${node}" journalctl -x -t "${log_id}" --since '"'"${datetime}"'"' | grep "${message}"
}

# Create a pod then assert it fails to run. Use in tests that you expect the
# pod creation to fail.
#
# Note: a good testing practice is to afterwards check that the pod creation
# failed because of the expected reason.
#
# Parameters:
#	$1 - the pod configuration file.
# 	$2 - the duration to wait for the container to fail. Defaults to 120. (optional)
#
assert_pod_fail() {
	local container_config="$1"
	local duration="${2:-120}"

	echo "In assert_pod_fail: ${container_config}"
	echo "Attempt to create the container but it should fail"

	retry_kubectl_apply "${container_config}"
	if ! pod_name=$(kubectl get pods -o jsonpath='{.items..metadata.name}'); then
		echo "Failed to create the pod"
		return 1
	fi

	local elapsed_time=0
	local sleep_time=5
	while true; do
		echo "Waiting for a container to fail"
		sleep "${sleep_time}"
		elapsed_time=$((elapsed_time+sleep_time))
		waiting_reason=$(kubectl get pod "${pod_name}" \
			-o jsonpath='{.status.containerStatuses[0].state.waiting.reason}' 2>/dev/null || true)
		terminated_reason=$(kubectl get pod "${pod_name}" \
			-o jsonpath='{.status.containerStatuses[0].state.terminated.reason}' 2>/dev/null || true)
		# BackOff/CrashLoopBackOff = container repeatedly failed; RunContainerError = e.g. image pull in guest failed
		if [[ "${waiting_reason}" == *BackOff* ]] || [[ "${waiting_reason}" == *RunContainerError* ]]; then
			return 0
		fi
		if [[ "${terminated_reason}" == "StartError" ]] || [[ "${terminated_reason}" == "Error" ]]; then
			return 0
		fi
		if [[ "${elapsed_time}" -gt "${duration}" ]]; then
			echo "The container does not get into a failing state" >&2
			break
		fi
	done
	return 1

}

# Create a pod then assert it remains in ContainerCreating.
#
# Parameters:
#	$1 - the pod configuration file.
# 	$2 - the duration to wait (seconds). Defaults to 60. (optional)
#
assert_pod_container_creating() {
	local container_config="$1"
	local duration="${2:-60}"

	echo "In assert_pod_container_creating: ${container_config}"
	echo "Attempt to create the container but it should stay in creating state"

	retry_kubectl_apply "${container_config}"
	if ! pod_name=$(kubectl get pods -o jsonpath='{.items..metadata.name}'); then
		echo "Failed to create the pod"
		return 1
	fi

	local elapsed_time=0
	local sleep_time=5
	while true; do
		sleep "${sleep_time}"
		elapsed_time=$((elapsed_time+sleep_time))
		reason=$(kubectl get pod "${pod_name}" -o jsonpath='{.status.containerStatuses[0].state.waiting.reason}' 2>/dev/null || true)
		phase=$(kubectl get pod "${pod_name}" -o jsonpath='{.status.phase}' 2>/dev/null || true)
		if [[ "${phase}" != "Pending" ]]; then
			echo "Expected pod to remain Pending, got phase: ${phase}" >&2
			return 1
		fi
		if [[ -n "${reason}" && "${reason}" != "ContainerCreating" ]]; then
			echo "Expected ContainerCreating, got: ${reason}" >&2
			return 1
		fi
		if [[ "${elapsed_time}" -ge "${duration}" ]]; then
			return 0
		fi
	done
}

# Check the pulled rootfs on host for given node and sandbox_id
#
# Parameters:
#	$1 - the k8s worker node name
#	$2 - the sandbox id for kata container
#	$3 - the expected count of pulled rootfs
#
assert_rootfs_count() {
	local node="$1"
	local sandbox_id="$2"
	local expect_count="$3"
	local allrootfs=""

	# verify that the sandbox_id is not empty;
	# otherwise, the command $(exec_host $node "find /run/kata-containers/shared/sandboxes/${sandbox_id} -name rootfs -type d")
	# may yield an unexpected count of rootfs.
	if [[ -z "${sandbox_id}" ]]; then
		return 1
	fi

	# Max loop 3 times to get all pulled rootfs for given sandbox_id
	for _ in {1..3}
	do
		allrootfs=$(exec_host "${node}" "find /run/kata-containers/shared/sandboxes/${sandbox_id} -name rootfs -type d")
		if [[ -n "${allrootfs}" ]]; then
			break
		else
			sleep 1
		fi
	done
	echo "allrootfs is: ${allrootfs}"
	count=$(echo "${allrootfs}" | grep -o "rootfs" | wc -l) || true
	echo "count of container rootfs in host is: ${count}, expect count is less than, or equal to: ${expect_count}"
	[[ "${expect_count}" -ge "${count}" ]]
}

# Create a pod configuration out of a template file.
#
# Parameters:
#	$1 - the container image.
#	$2 - the runtimeclass, is not optional.
#	$3 - runAsUser, optional.
#	$4 - runAsGroup, optional.
#	$5 - supplementalGroups, optional.
#
# Return:
# 	the path to the configuration file. The caller should not care about
# 	its removal afterwards as it is created under the bats temporary
# 	directory.
#
new_pod_config() {
	# shellcheck disable=SC2154
	local FIXTURES_DIR="${BATS_TEST_DIRNAME}/runtimeclass_workloads"
	local base_config="${FIXTURES_DIR}/pod-config.yaml.in"
	local image="${1}"
	local runtimeclass="${2}"
	local run_as_user="${3:-}"
	local run_as_group="${4:-}"
	local supplemental_groups="${5:-}"
	local new_config

	[[ -n "${runtimeclass}" ]] || return 1

	# shellcheck disable=SC2154
	new_config=$(mktemp "${BATS_FILE_TMPDIR}/pod-config.XXXXXX.yaml")
	IMAGE="${image}" RUNTIMECLASS="${runtimeclass}" envsubst < "${base_config}" > "${new_config}"

	if [[ -n "${run_as_user}${run_as_group}${supplemental_groups}" ]]; then
		set_pod_spec_security_context "${new_config}" ".spec" "${run_as_user}" "${run_as_group}" "${supplemental_groups}"
	fi

	echo "${new_config}"
}

set_pod_spec_security_context() {
	local yaml="${1}"
	local spec_path="${2}"
	local run_as_user="${3}"
	local run_as_group="${4}"
	local supplemental_groups="${5:-}"
	local expression

	expression=""

	if [[ -n "${run_as_user}" ]]; then
		expression+="${spec_path}.securityContext.runAsUser = ${run_as_user}"
	fi

	if [[ -n "${run_as_group}" ]]; then
		[[ -n "${expression}" ]] && expression+=" | "
		expression+="${spec_path}.securityContext.runAsGroup = ${run_as_group}"
	fi

	if [[ -n "${supplemental_groups}" ]]; then
		[[ -n "${expression}" ]] && expression+=" | "
		expression+="${spec_path}.securityContext.supplementalGroups = [${supplemental_groups}]"
	fi

	[[ -n "${expression}" ]] || return 0

	yq -i "${expression}" "${yaml}"
}

# Set an annotation on configuration metadata.
#
# Usually you will pass a pod configuration file where the 'metadata'
# is relative to the 'root' path. Other configuration files like deployments,
# the annotation should be set on 'spec.template.metadata', so use the 4th
# parameter of this function to pass the base metadata path (for deployments
# cases, it will be 'spec.template' for example).
#
# Parameters:
#	$1 - the yaml file
#	$2 - the annotation key
#	$3 - the annotation value
#	$4 - (optional) base metadata path
set_metadata_annotation() {
	local yaml="${1}"
	local key="${2}"
	local value="${3}"
	local metadata_path="${4:-}"
	local annotation_key=""

	[[ -n "${metadata_path}" ]] && annotation_key+="${metadata_path}."

	annotation_key+="metadata.annotations.\"${key}\""

	echo "${annotation_key}"
	# yq set annotations in yaml. Quoting the key because it can have
	# dots.
	yq -i ".${annotation_key} = \"${value}\"" "${yaml}"

	# shellcheck disable=SC2154
	if [[ "${key}" =~ kernel_params ]] && [[ "${KATA_HYPERVISOR}" == qemu-se* ]]; then
		# A secure boot image for IBM SE should be rebuilt according to the KBS configuration.
		if [[ -z "${IBM_SE_CREDS_DIR:-}" ]]; then
			>&2 echo "ERROR: IBM_SE_CREDS_DIR is empty"
			return 1
		fi
		if [[ "${KATA_HYPERVISOR}" == "qemu-se-runtime-rs" ]]; then
			export SE_COMPOSABLE="yes"
			# Seed the CoCo extension verity params so the rebuilt SE image seals
			# the actual root hash into its kernel cmdline.  The file is absent on
			# s390x (unmeasured extension); the bare-key fallback in lib_se.sh
			# handles that case correctly.
			local root_hash_file="/opt/kata/share/kata-containers/root_hash_coco-extension.txt"
			if [[ -f "${root_hash_file}" ]]; then
				COCO_VERITY_PARAMS="$(< "${root_hash_file}")"
				export COCO_VERITY_PARAMS
			fi
		fi
		repack_secure_image "${value}" "${IBM_SE_CREDS_DIR}" "true"
	fi
}

# Set the command for container spec.
#
# Parameters:
#	$1 - the yaml file
#	$2 - the index of the container
#	$N - the command values
#
set_container_command() {
	local yaml="${1}"
	local container_idx="${2}"
	shift 2

	echo "YAML file: ${yaml}, and setting container[${container_idx}] command to: $*"

	# Set the full command array once (yq v4 syntax)
	local arr
	arr="$(printf '"%s",' "$@" | sed 's/,$//')"
	yq -i e ".spec.containers[${container_idx}].command = [${arr}]" "${yaml}"
}

# Set the node name on configuration spec.
#
# Parameters:
#	$1 - the yaml file
#	$2 - the node name
#
set_node() {
	local yaml="$1"
	local node="$2"
	local kind
	local spec
	[[ -n "${node}" ]] || return 1

	kind="$(yq -r '.kind' "${yaml}")"
	if [[ "${kind}" = "Job" ]]; then
		spec=".spec.template.spec.nodeName"
	else
		spec=".spec.nodeName"
	fi

  yq -i \
    "${spec} = \"${node}\"" \
    "${yaml}"
}
