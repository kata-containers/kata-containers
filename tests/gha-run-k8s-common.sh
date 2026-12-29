#!/usr/bin/env bash

# Copyright (c) 2023 Microsoft Corporation
#
# SPDX-License-Identifier: Apache-2.0

tests_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=/dev/null
source "${tests_dir}/common.bash"
# shellcheck source=/dev/null
source "${tests_dir}/hypervisor_helpers.sh"
: "${kubernetes_dir:=${tests_dir}/integration/kubernetes}"
# repo_root_dir is set by common.bash
# shellcheck disable=SC2154
helm_chart_dir="${repo_root_dir}/tools/packaging/kata-deploy/helm-chart/kata-deploy"

AZ_REGION="${AZ_REGION:-eastus2}"
AZ_NODEPOOL_TAGS="${AZ_NODEPOOL_TAGS:-}"
GENPOLICY_PULL_METHOD="${GENPOLICY_PULL_METHOD:-oci-distribution}"
GH_PR_NUMBER="${GH_PR_NUMBER:-}"
# Cluster network stack for kubeadm deployments: ipv4, ipv6 (single-stack
# IPv6) or dual (IPv4 primary, IPv6 secondary).
K8S_IP_FAMILY="${K8S_IP_FAMILY:-ipv4}"
# CNI for kubeadm deployments: flannel or bridge. Defaults to flannel for ipv4
# and bridge otherwise, as only bridge is set up for IPv6.
if [[ -z "${K8S_CNI:-}" ]]; then
	K8S_CNI="flannel"
	[[ "${K8S_IP_FAMILY}" == "ipv4" ]] || K8S_CNI="bridge"
fi
HELM_DEFAULT_INSTALLATION="${HELM_DEFAULT_INSTALLATION:-false}"
HELM_AGENT_HTTPS_PROXY="${HELM_AGENT_HTTPS_PROXY:-}"
HELM_AGENT_NO_PROXY="${HELM_AGENT_NO_PROXY:-}"
HELM_ALLOWED_HYPERVISOR_ANNOTATIONS="${HELM_ALLOWED_HYPERVISOR_ANNOTATIONS:-}"
# Runtime annotations the suites set on their pods. Only the hypervisor ones a
# configuration enables are forwarded by default, and these are not hypervisor
# annotations, so containerd would drop them before the shim ever saw them.
HELM_EXTRA_POD_ANNOTATIONS="${HELM_EXTRA_POD_ANNOTATIONS:-\
io.katacontainers.config.runtime.create_container_timeout,\
io.katacontainers.config.runtime.disable_guest_seccomp,\
io.katacontainers.config.runtime.sandbox_cgroup_only}"
HELM_CREATE_RUNTIME_CLASSES="${HELM_CREATE_RUNTIME_CLASSES:-}"
HELM_CREATE_DEFAULT_RUNTIME_CLASS="${HELM_CREATE_DEFAULT_RUNTIME_CLASS:-}"
HELM_DEBUG="${HELM_DEBUG:-}"
HELM_DEVKIT="${HELM_DEVKIT:-}"
HELM_DEFAULT_SHIM="${HELM_DEFAULT_SHIM:-}"
HELM_IMAGE_REFERENCE="${HELM_IMAGE_REFERENCE:-}"
HELM_IMAGE_TAG="${HELM_IMAGE_TAG:-}"
HELM_K8S_DISTRIBUTION="${HELM_K8S_DISTRIBUTION:-}"
HELM_PULL_TYPE_MAPPING="${HELM_PULL_TYPE_MAPPING:-}"
HELM_SHIMS="${HELM_SHIMS:-}"
HELM_SNAPSHOTTER_HANDLER_MAPPING="${HELM_SNAPSHOTTER_HANDLER_MAPPING:-}"
HELM_EXPERIMENTAL_SETUP_SNAPSHOTTER="${HELM_EXPERIMENTAL_SETUP_SNAPSHOTTER:-}"
HELM_EXPERIMENTAL_FORCE_GUEST_PULL="${HELM_EXPERIMENTAL_FORCE_GUEST_PULL:-}"
HELM_VERIFY_DEPLOYMENT="${HELM_VERIFY_DEPLOYMENT:-false}"
KATA_DEPLOY_WAIT_TIMEOUT="${KATA_DEPLOY_WAIT_TIMEOUT:-900}"
KATA_HOST_OS="${KATA_HOST_OS:-}"
KUBERNETES="${KUBERNETES:-}"
K8S_TEST_HOST_TYPE="${K8S_TEST_HOST_TYPE:-small}"
TEST_CLUSTER_NAMESPACE="${TEST_CLUSTER_NAMESPACE:-}"
CONTAINER_RUNTIME="${CONTAINER_RUNTIME:-containerd}"
SNAPSHOTTER="${SNAPSHOTTER:-}"
EROFS_SNAPSHOTTER_MODE="${EROFS_SNAPSHOTTER_MODE:-}"
EROFS_MERGE_MODE="${EROFS_MERGE_MODE:-}"
# What kata-deploy takes erofs-utils from, the runners having none new enough of
# their own. Only amd64 and arm64 are published, which is every runner the erofs
# jobs use.
EROFS_UTILS_IMAGE="${EROFS_UTILS_IMAGE:-quay.io/kata-containers/erofs-utils:1.9.3}"

helm_release_registered() {
	helm status "${1}" -n "${2}" &>/dev/null
}

# `helm upgrade --install` installs only when there is no release at all; one
# with no deployed revision takes the upgrade path, which refuses.
helm_release_has_deployed_revision() {
	helm history "${1}" -n "${2}" -o json 2>/dev/null |
		jq -e 'any(.[]; .status == "deployed")' &>/dev/null
}

# A last resort: an uninstall re-runs the release's own pre-delete hooks, so a
# release whose hooks cannot succeed is otherwise never removed. The nodes keep
# whatever the install put on them.
helm_purge_release() {
	local release_name="${1}"
	local namespace="${2}"

	echo "Purging the '${release_name}' release with its hooks skipped" >&2
	helm uninstall "${release_name}" -n "${namespace}" \
		--ignore-not-found --no-hooks --wait --timeout 5m || true

	helm_release_registered "${release_name}" "${namespace}" || return 0

	# helm will not touch a release it cannot uninstall, and its storage for one
	# is a Secret per revision.
	echo "The '${release_name}' release outlived --no-hooks; deleting its storage" >&2
	kubectl -n "${namespace}" delete secret \
		-l "owner=helm,name=${release_name}" --ignore-not-found || true
}

# Wait for the Kubernetes API to recover after kata-deploy uninstall, then
# retry the uninstall to purge any stale helm release state. On k3s/rke2,
# the SIGTERM cleanup restarts the CRI runtime which takes down the API.
# Arguments:
#   $1 - helm release name
#   $2 - helm namespace
wait_for_api_and_retry_uninstall() {
	local release_name="${1}"
	local namespace="${2}"

	local api_wait=0
	local api_timeout=300
	while [[ "${api_wait}" -lt "${api_timeout}" ]]; do
		if kubectl get nodes --request-timeout=5s &>/dev/null; then
			echo "Kubernetes API is available after uninstall"
			break
		fi
		echo "Waiting for API to recover after uninstall... (${api_wait}s/${api_timeout}s)"
		sleep 5
		api_wait=$((api_wait + 5))
	done

	helm uninstall "${release_name}" -n "${namespace}" \
		--ignore-not-found --wait --timeout 5m || true

	# A release left registered fails the next job, not this one.
	if helm_release_registered "${release_name}" "${namespace}"; then
		helm_purge_release "${release_name}" "${namespace}"
	fi
}

# True when every node reports Ready. An unreachable API answers nothing, so
# that counts as false here and leaves the caller to ask again.
all_nodes_ready() {
	local ready

	ready="$(kubectl get nodes -o json --request-timeout=10s 2>/dev/null |
		jq -r '.items[].status.conditions[] | select(.type == "Ready") | .status')" ||
		return 1

	[[ -n "${ready}" ]] || return 1

	! grep -qv '^True$' <<< "${ready}"
}

# Wait for every node to report Ready, which after an uninstall means waiting
# for the API to come back too.
#
# `kubectl wait` is a single watch and gives up when its connection breaks,
# which is exactly what a control plane restarting under it does - and on
# microk8s the control plane runs on the very containerd the SIGTERM cleanup
# restarts. Polling makes an API that is still on its way back a retry rather
# than a verdict.
# Arguments:
#   $1 - (Optional) seconds to wait, default 300
wait_for_nodes_ready() {
	local timeout="${1:-300}"

	if waitForProcess "${timeout}" 5 all_nodes_ready; then
		return 0
	fi

	echo "not every node became Ready within ${timeout}s" >&2
	kubectl get nodes || true
	return 1
}

function _print_instance_type() {
	case "${K8S_TEST_HOST_TYPE}" in
		small)
			echo "Standard_D2s_v5"
			;;
		all|normal)
			echo "Standard_D4s_v5"
			;;
		*)
			echo "Unknown instance type '${K8S_TEST_HOST_TYPE}'" >&2
			exit 1
	esac
}

# Print the cluster name set by $AKS_NAME or generated out of runtime
# metadata (e.g. pull request number, commit SHA, etc).
#
function _print_cluster_name() {
	local test_type="${1:-k8s}"
	local short_sha
	local metadata

	if [[ -n "${AKS_NAME:-}" ]]; then
		echo "${AKS_NAME}"
	else
		short_sha="$(git rev-parse --short=12 HEAD)"
		metadata="${GH_PR_NUMBER}-${short_sha}-${KATA_HYPERVISOR}-${KATA_HOST_OS}-${SNAPSHOTTER}-amd64-${K8S_TEST_HOST_TYPE:0:1}-${GENPOLICY_PULL_METHOD:0:1}"
		# Compute the SHA1 digest of the metadata part to keep the name less
		# than the limit of 63 chars of AKS
		echo "${test_type}-$(sha1sum <<< "${metadata}" | cut -d' ' -f1)"
	fi
}

function _print_rg_name() {
	test_type="${1:-k8s}"

	echo "${AZ_RG:-"kataCI-$(_print_cluster_name "${test_type}")"}"
}

# Enable the approuting routing add-on to AKS.
# Use with ingress to expose a service API externally.
#
function enable_cluster_approuting() {
	local test_type="${1:-k8s}"
	local cluster_name
	local rg

	rg="$(_print_rg_name "${test_type}")"
	cluster_name="$(_print_cluster_name "${test_type}")"

	az aks approuting enable -g "${rg}" -n "${cluster_name}"
}

function create_cluster() {
	test_type="${1:-k8s}"
	local short_sha
	local tags
	local rg
	local aks_create

	# First ensure it didn't fail to get cleaned up from a previous run.
	delete_cluster "${test_type}" || true

	rg="$(_print_rg_name "${test_type}")"

	short_sha="$(git rev-parse --short=12 HEAD)"
	tags=("GH_PR_NUMBER=${GH_PR_NUMBER:-}" \
		"SHORT_SHA=${short_sha}" \
		"KATA_HYPERVISOR=${KATA_HYPERVISOR}"\
		"KATA_HOST_OS=${KATA_HOST_OS:-}" \
		"SNAPSHOTTER=${SNAPSHOTTER}" \
		"K8S_TEST_HOST_TYPE=${K8S_TEST_HOST_TYPE:0:1}" \
		"GENPOLICY_PULL_METHOD=${GENPOLICY_PULL_METHOD:0:1}")

	az group create \
		-l "${AZ_REGION}" \
		-n "${rg}"

	# Required by e.g. AKS App Routing for KBS installation.
	az extension add --name aks-preview --version 21.0.0b8

	# Create the cluster.
	aks_create=(az aks create
		-g "${rg}"
		--node-resource-group "node-${rg}"
		-n "$(_print_cluster_name "${test_type}")"
		-s "$(_print_instance_type)"
		--node-count 1
		--generate-ssh-keys
		--tags "${tags[@]}")
	[[ "${KATA_HOST_OS}" = "cbl-mariner" ]] && aks_create+=( --os-sku AzureLinux --workload-runtime KataVmIsolation)
	[[ -n "${AZ_NODEPOOL_TAGS}" ]] && aks_create+=(--nodepool-tags "${AZ_NODEPOOL_TAGS}")
	"${aks_create[@]}"
}

function install_bats() {
	local bats_version
	if command -v bats &>/dev/null && bats_version=$(bats --version); then
		echo "${bats_version}"
		if version_greater_than_equal "${bats_version#Bats }" "1.10.0"; then
			return
		fi
	fi

	source /etc/os-release
	case "${ID}" in
		ubuntu)
			# Only use the noble repository on Ubuntu 24.04.
			if [[ "${VERSION_ID:-}" == "24.04" ]]; then
				# Installing bats from the noble repo.
				sudo apt install -y software-properties-common
				sudo add-apt-repository 'deb http://archive.ubuntu.com/ubuntu/ noble universe'
				sudo apt install -y bats
				sudo add-apt-repository --remove 'deb http://archive.ubuntu.com/ubuntu/ noble universe'
			else
				sudo apt install -y bats
			fi
			;;
		*)
			echo "${ID} is not a supported distro, install bats manually"
			;;
	esac

}

function get_cluster_credentials() {
	test_type="${1:-k8s}"

	az aks get-credentials \
		--overwrite-existing \
		-g "$(_print_rg_name "${test_type}")" \
		-n "$(_print_cluster_name "${test_type}")"
}

function delete_cluster() {
	test_type="${1:-k8s}"
	local rg
	rg="$(_print_rg_name "${test_type}")"

	if [[ "$(az group exists -g "${rg}")" == "true" ]]; then
		az group delete -g "${rg}" --yes
	fi
}

function delete_cluster_kcli() {
	CLUSTER_NAME="${CLUSTER_NAME:-kata-k8s}"
	kcli delete -y kube "${CLUSTER_NAME}"
}

function get_nodes_and_pods_info() {
	kubectl debug "$(kubectl get nodes -o name)" -it --image=quay.io/kata-containers/kata-debug:latest || true
	kubectl get pods -o name | grep node-debugger | xargs kubectl delete || true
}

function setup_crio() {
	local k0s_latest_url
	k0s_latest_url=$(curl -sI -L -o /dev/null -w '%{url_effective}' https://github.com/k0sproject/k0s/releases/latest)
	local k0s_version=${k0s_latest_url##*/}
	local crio_version=${k0s_version%.*+*}
	crio_version=${crio_version#v}

	install_crio "${crio_version}"
	overwrite_crio_config

	install_cri_tools
}

function deploy_k0s() {
	curl -sSLf https://get.k0s.sh | sudo sh

	# In this case we explicitly want word splitting when calling k0s
	# with extra parameters. For CI we set containerd=debug for kata-deploy and runtime debugging.
	# shellcheck disable=SC2086
	sudo k0s install controller --single --logging=containerd=debug,etcd=info,konnectivity-server=1,kube-apiserver=1,kube-controller-manager=1,kube-scheduler=1,kubelet=1 ${KUBERNETES_EXTRA_PARAMS:-}

	# kube-router decided to use :8080 for its metrics, and this seems
	# to be a change that affected k0s 1.30.0+, leading to kube-router
	# pod crashing all the time and anything can actually be started
	# after that.
	#
	# Due to this issue, let's simply use a different port (:9999) and
	# move on with our tests.
	sudo mkdir -p /etc/k0s
	k0s config create | sudo tee /etc/k0s/k0s.yaml
	sudo sed -i -e "s/metricsPort: 8080/metricsPort: 9999/g" /etc/k0s/k0s.yaml

	# Set CRI runtime-request-timeout to 10m (same as kubeadm) for CoCo and long-running create requests.
	# Use a fragment file and eval-all so mikefarah/yq v4 (used in CI) handles the nested structure correctly.
	ensure_yq
	worker_profiles_fragment=$(mktemp)
	cat <<-'WORKER_PROFILES' > "${worker_profiles_fragment}"
	- name: default
	  values:
	    apiVersion: kubelet.config.k8s.io/v1beta1
	    kind: KubeletConfiguration
	    runtimeRequestTimeout: 10m
	WORKER_PROFILES
	sudo cat /etc/k0s/k0s.yaml | yq eval-all 'select(fileIndex==0).spec.workerProfiles = select(fileIndex==1) | select(fileIndex==0)' - "${worker_profiles_fragment}" | sudo tee /etc/k0s/k0s.yaml
	rm -f "${worker_profiles_fragment}"

	sudo k0s start

	# This is an arbitrary value that came up from local tests
	sleep 120s

	# Download the kubectl binary into /usr/bin so we can avoid depending
	# on `k0s kubectl` command
	ARCH=$(arch_to_golang)

	kubectl_version=$(sudo k0s kubectl version 2>/dev/null | grep "Client Version" | sed -e 's/Client Version: //')
	sudo curl -fL --progress-bar -o /usr/bin/kubectl https://dl.k8s.io/release/"${kubectl_version}"/bin/linux/"${ARCH}"/kubectl
	sudo chmod +x /usr/bin/kubectl

	mkdir -p ~/.kube
	sudo cp /var/lib/k0s/pki/admin.conf ~/.kube/config
	sudo chown "${USER}":"${USER}" ~/.kube/config
}

function deploy_k3s() {
	# Set CRI runtime-request-timeout to 600s (same as kubeadm) for CoCo and long-running create requests.
	curl -sfL https://get.k3s.io | sh -s - --write-kubeconfig-mode 644 --kubelet-arg runtime-request-timeout=600s

	# This is an arbitrary value that came up from local tests
	sleep 120s

	# Download the kubectl binary into /usr/bin and remove /usr/local/bin/kubectl
	#
	# We need to do this to avoid hitting issues like:
	# ```sh
	# error: open /etc/rancher/k3s/k3s.yaml.lock: permission denied
	# ```
	# Which happens basically because k3s links `/usr/local/bin/kubectl`
	# to `/usr/local/bin/k3s`, and that does extra stuff that vanilla
	# `kubectl` doesn't do.
	ARCH=$(arch_to_golang)

	kubectl_version=$(/usr/local/bin/k3s kubectl version --client=true 2>/dev/null | grep "Client Version" | sed -e 's/Client Version: //' -e 's/+k3s[0-9]\+//')
	sudo curl -fL --progress-bar -o /usr/bin/kubectl https://dl.k8s.io/release/"${kubectl_version}"/bin/linux/"${ARCH}"/kubectl
	sudo chmod +x /usr/bin/kubectl
	sudo rm -rf /usr/local/bin/kubectl

	mkdir -p ~/.kube
	cp /etc/rancher/k3s/k3s.yaml ~/.kube/config
}

function create_cluster_kcli() {
	CLUSTER_NAME="${CLUSTER_NAME:-kata-k8s}"

	delete_cluster_kcli || true

	kcli create kube "${KUBE_TYPE:-generic}" \
		-P domain="kata.com" \
		-P pool="${LIBVIRT_POOL:-default}" \
		-P ctlplanes="${CLUSTER_CONTROL_NODES:-1}" \
		-P workers="${CLUSTER_WORKERS:-1}" \
		-P network="${LIBVIRT_NETWORK:-default}" \
		-P image="${CLUSTER_IMAGE:-ubuntu2404}" \
		-P sdn=flannel \
		-P nfs=false \
		-P disk_size="${CLUSTER_DISK_SIZE:-20}" \
		"${CLUSTER_NAME}"

	export KUBECONFIG="${HOME}/.kcli/clusters/${CLUSTER_NAME}/auth/kubeconfig"

	local cmd="kubectl get nodes | grep '.*worker.*\<Ready\>'"
	echo "Wait at least one worker be Ready"
	if ! waitForProcess "330" "30" "${cmd}"; then
		echo "ERROR: worker nodes not ready."
		kubectl get nodes
		return 1
	fi

	# Ensure that system pods are running or completed.
	cmd="[ \$(kubectl get pods -A --no-headers | grep -v 'Running\|Completed' | wc -l) -eq 0 ]"
	echo "Wait system pods be running or completed"
	if ! waitForProcess "90" "30" "${cmd}"; then
		echo "ERROR: not all pods are Running or Completed."
		kubectl get pods -A
		return 1
	fi
}

function deploy_rke2() {
	curl -sfL https://get.rke2.io | sudo sh -

	# Set CRI runtime-request-timeout to 600s (same as kubeadm) for CoCo and long-running create requests.
	sudo mkdir -p /etc/rancher/rke2
	printf '%s\n' 'kubelet-arg:' '  - --runtime-request-timeout=600s' | sudo tee /etc/rancher/rke2/config.yaml

	sudo systemctl enable --now rke2-server.service

	# This is an arbitrary value that came up from local tests
	sleep 120s

	# Link the kubectl binary into /usr/bin
	sudo ln -sf /var/lib/rancher/rke2/bin/kubectl /usr/local/bin/kubectl

	mkdir -p ~/.kube
	sudo cp /etc/rancher/rke2/rke2.yaml ~/.kube/config
	sudo chown "${USER}":"${USER}" ~/.kube/config
}

function deploy_microk8s() {
	sudo snap install microk8s --classic
	# Set CRI runtime-request-timeout to 600s (same as kubeadm) for CoCo and long-running create requests.
	echo '--runtime-request-timeout=600s' | sudo tee -a /var/snap/microk8s/current/args/kubelet
	sudo microk8s stop
	sudo microk8s start
	sudo usermod -a -G microk8s "${USER}"
	mkdir -p ~/.kube
	# As we want to call microk8s with sudo, we're safe to ignore SC2024 here
	# shellcheck disable=SC2024
	sudo microk8s kubectl config view --raw > ~/.kube/config
	sudo chown "${USER}":"${USER}" ~/.kube/config

	# These are arbitrary values
	sudo microk8s status --wait-ready --timeout 300

	# install kubectl
	ARCH=$(arch_to_golang)
	kubectl_version=$(sudo microk8s version | grep -oe 'v[0-9]\+\(\.[0-9]\+\)*')
	sudo curl -fL --progress-bar -o /usr/bin/kubectl https://dl.k8s.io/release/"${kubectl_version}"/bin/linux/"${ARCH}"/kubectl
	sudo chmod +x /usr/bin/kubectl
	sudo rm -rf /usr/local/bin/kubectl
}

function install_system_dependencies() {
	dependencies="${1}"

	apt_get_update
	sudo apt-get -y install "${dependencies}"
}

function load_k8s_needed_modules() {
	sudo modprobe overlay
	sudo modprobe br_netfilter
}

function set_k8s_network_parameters() {
	sudo sysctl -w net.bridge.bridge-nf-call-iptables=1
	sudo sysctl -w net.ipv4.ip_forward=1
	sudo sysctl -w net.bridge.bridge-nf-call-ip6tables=1

	if k8s_has_ipv6; then
		sudo sysctl -w net.ipv6.conf.all.disable_ipv6=0
		sudo sysctl -w net.ipv6.conf.default.disable_ipv6=0
		sudo sysctl -w net.ipv6.conf.all.forwarding=1
	fi
}

function disable_swap() {
	sudo swapoff -a
}

# Addressing for the ipv6 and dual K8S_IP_FAMILY clusters. GitHub-hosted
# runners have no routable IPv6, so the node gets a ULA address on a dummy
# interface. Image pulls still go through the host's own uplink.
k8s_node_ipv6_iface="kata-k8s-v6"
k8s_node_ipv6="fd00:10:1::1"
k8s_pod_subnet_ipv4="10.244.0.0/16"
k8s_pod_subnet_ipv6="fd00:10:244::/56"
k8s_service_subnet_ipv4="10.96.0.0/12"
k8s_service_subnet_ipv6="fd00:10:96::/112"
k8s_cni_subnet_ipv4="10.244.0.0/24"
k8s_cni_subnet_ipv6="fd00:10:244::/64"

function k8s_has_ipv4() {
	[[ "${K8S_IP_FAMILY}" == "ipv4" || "${K8S_IP_FAMILY}" == "dual" ]]
}

function k8s_has_ipv6() {
	[[ "${K8S_IP_FAMILY}" == "ipv6" || "${K8S_IP_FAMILY}" == "dual" ]]
}

function join_by_comma() {
	local IFS=","
	echo "$*"
}

function validate_k8s_ip_family() {
	case "${K8S_IP_FAMILY}" in
		ipv4|ipv6|dual) ;;
		*) die "Unsupported K8S_IP_FAMILY=${K8S_IP_FAMILY}. Supported values: ipv4, ipv6, dual" ;;
	esac

	if k8s_has_ipv6 && [[ "${KUBERNETES}" != "kubeadm" && "${KUBERNETES}" != "vanilla" ]]; then
		die "K8S_IP_FAMILY=${K8S_IP_FAMILY} is only supported with kubeadm, not ${KUBERNETES}"
	fi

	case "${K8S_CNI}" in
		bridge) ;;
		flannel)
			if k8s_has_ipv6; then
				die "K8S_CNI=flannel is only set up for K8S_IP_FAMILY=ipv4, not ${K8S_IP_FAMILY}"
			fi
			;;
		*) die "Unsupported K8S_CNI=${K8S_CNI}. Supported values: flannel, bridge" ;;
	esac
}

function setup_k8s_node_ipv6_address() {
	ip link show "${k8s_node_ipv6_iface}" &>/dev/null || \
		sudo ip link add "${k8s_node_ipv6_iface}" type dummy
	sudo ip link set "${k8s_node_ipv6_iface}" up
	sudo ip -6 addr replace "${k8s_node_ipv6}/64" dev "${k8s_node_ipv6_iface}" nodad
}

function get_k8s_node_ipv4() {
	ip -4 route get 1.1.1.1 | awk '{ for (i = 1; i < NF; i++) if ($i == "src") { print $(i + 1); exit } }'
}

# Accept pod traffic in FORWARD for one family; the runner's Docker install
# sets the FORWARD policy to DROP.
function allow_k8s_pod_forwarding() {
	local iptables_cmd="$1"
	local subnet="$2"
	local direction

	for direction in -s -d; do
		sudo "${iptables_cmd}" -C FORWARD "${direction}" "${subnet}" -j ACCEPT 2>/dev/null || \
			sudo "${iptables_cmd}" -I FORWARD "${direction}" "${subnet}" -j ACCEPT
	done
}

# Flannel picks its interface from the default route, which the runners lack
# for IPv6. A single node only needs a local bridge, so use the bridge plugin
# shipped by kubernetes-cni. It does not connect pods across nodes.
function deploy_k8s_bridge_cni() {
	local -a ranges=()
	local -a routes=()

	if k8s_has_ipv4; then
		ranges+=("[{\"subnet\": \"${k8s_cni_subnet_ipv4}\"}]")
		routes+=('{"dst": "0.0.0.0/0"}')
		allow_k8s_pod_forwarding iptables "${k8s_cni_subnet_ipv4}"
	fi
	if k8s_has_ipv6; then
		ranges+=("[{\"subnet\": \"${k8s_cni_subnet_ipv6}\"}]")
		routes+=('{"dst": "::/0"}')
		allow_k8s_pod_forwarding ip6tables "${k8s_cni_subnet_ipv6}"
	fi

	sudo mkdir -p /etc/cni/net.d
	cat <<EOF | sudo tee /etc/cni/net.d/10-kata-k8s-bridge.conflist
{
  "cniVersion": "1.0.0",
  "name": "kata-k8s-bridge",
  "plugins": [
    {
      "type": "bridge",
      "bridge": "cni0",
      "isGateway": true,
      "ipMasq": true,
      "hairpinMode": true,
      "ipam": {
        "type": "host-local",
        "ranges": [$(join_by_comma "${ranges[@]}")],
        "routes": [$(join_by_comma "${routes[@]}")]
      }
    },
    {
      "type": "portmap",
      "capabilities": {"portMappings": true}
    }
  ]
}
EOF
}

# Deploys the latest k8s version, falling back to the previous minor if
# the latest has broken/missing package dependencies.
function do_deploy_k8s() {
	local k8s_version
	k8s_version=$(curl -Ls https://dl.k8s.io/release/stable.txt | cut -d. -f-2)
	[[ -z "${k8s_version}" ]] && die "Failed to fetch Kubernetes stable version"

	local major minor prev_version
	major="${k8s_version%%.*}"
	minor="${k8s_version##*.}"
	if [[ "${minor}" -eq 0 ]]; then
		die "Cannot fallback from ${k8s_version} (minor version is 0)"
	fi
	prev_version="${major}.$((minor - 1))"

	local version=""
	local candidate
	for candidate in "${k8s_version}" "${prev_version}"; do
		info "Trying Kubernetes ${candidate}"

		curl -fsSL "https://pkgs.k8s.io/core:/stable:/${candidate}/deb/Release.key" \
			| sudo gpg --batch --yes --no-tty --dearmor \
				-o /etc/apt/keyrings/kubernetes-apt-keyring.gpg
		echo "deb [signed-by=/etc/apt/keyrings/kubernetes-apt-keyring.gpg] https://pkgs.k8s.io/core:/stable:/${candidate}/deb/ /" \
			| sudo tee /etc/apt/sources.list.d/kubernetes.list

		# Pin the packages to ensure they'll be downloaded from the
		# pkgs.k8s.io repo.
		#
		# This is needed as the github runner uses the azure repo which
		# already has kubernetes packages, and those packages simply
		# don't work well with the runner.
		cat <<-EOF | sudo tee /etc/apt/preferences.d/kubernetes
		Package: kubelet kubeadm kubectl cri-tools kubernetes-cni
		Pin: origin pkgs.k8s.io
		Pin-Priority: 1000
		EOF

		apt_get_update
		if sudo apt-get -y install --dry-run kubeadm kubelet kubectl cri-tools \
			--allow-downgrades >/dev/null 2>&1; then
			version="${candidate}"
			break
		fi
		warn "Kubernetes ${candidate} packages have unmet dependencies, trying previous minor version"
	done

	if [[ -z "${version}" ]]; then
		echo "Failed to find a Kubernetes version with installable packages (tried ${k8s_version} and ${prev_version})" >&2
		return 1
	fi

	info "Installing Kubernetes ${version}"
	sudo apt-get -y install kubeadm kubelet kubectl cri-tools --allow-downgrades
	sudo apt-mark hold kubeadm kubelet kubectl

	# Deploy k8s using kubeadm with CreateContainerRequest (CRI) timeout set to 600s,
	# mainly for CoCo (Confidential Containers) tests (attestation, policy, image pull, VM start).
	local local_api_endpoint=""
	local kubelet_extra_args=""
	local -a node_ips=()
	local -a pod_subnets=()
	local -a service_subnets=()
	if k8s_has_ipv4; then
		pod_subnets+=("${k8s_pod_subnet_ipv4}")
		service_subnets+=("${k8s_service_subnet_ipv4}")
	fi
	if k8s_has_ipv6; then
		setup_k8s_node_ipv6_address

		if k8s_has_ipv4; then
			local node_ipv4
			node_ipv4="$(get_k8s_node_ipv4)"
			[[ -n "${node_ipv4}" ]] || die "Failed to find the node's IPv4 address"
			node_ips+=("${node_ipv4}")
		else
			local_api_endpoint="localAPIEndpoint:
  advertiseAddress: \"${k8s_node_ipv6}\""
		fi
		node_ips+=("${k8s_node_ipv6}")
		pod_subnets+=("${k8s_pod_subnet_ipv6}")
		service_subnets+=("${k8s_service_subnet_ipv6}")

		kubelet_extra_args="  kubeletExtraArgs:
  - name: node-ip
    value: \"$(join_by_comma "${node_ips[@]}")\""
	fi
	local networking
	networking="  podSubnet: \"$(join_by_comma "${pod_subnets[@]}")\"
  serviceSubnet: \"$(join_by_comma "${service_subnets[@]}")\""

	local kubeadm_config
	kubeadm_config="$(mktemp --tmpdir kubeadm-config.XXXXXX.yaml)"
	cat <<EOF | tee "${kubeadm_config}"
apiVersion: kubeadm.k8s.io/v1beta4
kind: InitConfiguration
${local_api_endpoint}
nodeRegistration:
  criSocket: "unix:///run/containerd/containerd.sock"
${kubelet_extra_args}
---
apiVersion: kubeadm.k8s.io/v1beta4
kind: ClusterConfiguration
networking:
${networking}
---
apiVersion: kubelet.config.k8s.io/v1beta1
kind: KubeletConfiguration
runtimeRequestTimeout: "600s"
EOF
	sudo kubeadm init --config "${kubeadm_config}"
	rm -f "${kubeadm_config}"
	mkdir -p "${HOME}/.kube"
	sudo cp -i /etc/kubernetes/admin.conf "${HOME}/.kube/config"
	sudo chown "$(id -u):$(id -g)" "${HOME}/.kube/config"

	if [[ "${K8S_CNI}" == "flannel" ]]; then
		kubectl apply -f https://github.com/flannel-io/flannel/releases/latest/download/kube-flannel.yml
	else
		deploy_k8s_bridge_cni
	fi

	# Untaint the node
	kubectl taint nodes --all node-role.kubernetes.io/control-plane-
}

# container_engine: containerd (only containerd is supported for now, support for crio is welcome)
# container_engine_version: major.minor (and then we'll install the latest patch release matching that major.minor)
function deploy_vanilla_k8s() {
	container_engine="${1}"
	container_engine_version="${2}"

	[[ -z "${container_engine}" ]] && die "container_engine is required"
	[[ -z "${container_engine_version}" ]] && die "container_engine_version is required"

	# Resolve minimum/latest to the actual version from versions.yaml (e.g. v1.7, v2.3)
	case "${container_engine_version}" in
		minimum|latest)
			container_engine_version=$(get_from_kata_deps ".externals.containerd.${container_engine_version}")
			;;
		*) ;;
	esac

	install_system_dependencies "runc"
	load_k8s_needed_modules
	set_k8s_network_parameters
	disable_swap
	case "${container_engine}" in
		containerd)
			install_cri_containerd "${container_engine_version}"
			;;
		*) die "${container_engine} is not a container engine supported by this script" ;;
	esac
	sudo systemctl daemon-reload && sudo systemctl restart "${container_engine}"
	local max_retries=5 retry_wait_sec=180 attempt=1
	while true; do
		local errexit_set=0
		local deploy_status

		# Detect if errexit (-e) is currently set and temporarily disable it
		if [[ $- == *e* ]]; then
			errexit_set=1
			set +e
		fi

		do_deploy_k8s
		deploy_status=$?

		# Restore errexit state if it was previously enabled
		if [[ ${errexit_set} -eq 1 ]]; then
			set -e
		fi
		if [[ ${deploy_status} -eq 0 ]]; then
			return 0
		fi
		if [[ ${attempt} -ge ${max_retries} ]]; then
			>&2 echo "do_deploy_k8s failed after ${max_retries} attempts"
			return 1
		fi
		>&2 echo "do_deploy_k8s attempt ${attempt}/${max_retries} failed, waiting ${retry_wait_sec}s before retry"
		sleep "${retry_wait_sec}"
		attempt=$((attempt + 1))
	done
}

function deploy_k8s() {
	echo "::group::Deploying ${KUBERNETES}"

	validate_k8s_ip_family

	case "${KUBERNETES}" in
		k0s) deploy_k0s ;;
		k3s) deploy_k3s ;;
		rke2) deploy_rke2 ;;
		microk8s) deploy_microk8s ;;
		kubeadm|vanilla)
			if [[ "${SNAPSHOTTER:-}" == "erofs" ]]; then
				# No erofs-utils is installed on the node on purpose: these
				# runners package nothing new enough, which is the very case
				# nodeBinaries exists for, so the install has to bring its
				# own.

				# fsverity is only needed here because, unlike
				# the docker and nerdctl jobs, these do enable
				# fs-verity on the layer blobs.
				sudo apt-get -y install --no-install-recommends fsverity

				# erofs, loop and the dm-verity targets are left unloaded on
				# purpose: kata-deploy's own privileged stage loads and persists
				# them, and pre-loading them here would hide it failing to.

				# Ensure fsverity is enabled on the disk, otherwise
				# fsverity won't work on the erofs-snapshotter side.
				#
				# Get the root device to enable fsverity on the disk.
				root_device="$(findmnt -v -n -o SOURCE /)"
				# This command is not destructive, at all, and that's
				# the way we should enable verity support on a live disk.
				sudo tune2fs -O verity "${root_device}"
			fi
			# CONTAINER_ENGINE and CONTAINER_ENGINE_VERSION are set by the caller
			# shellcheck disable=SC2153,SC2154
			deploy_vanilla_k8s "${CONTAINER_ENGINE}" "${CONTAINER_ENGINE_VERSION}"
			;;
		*) >&2 echo "${KUBERNETES} flavour is not supported"; exit 2 ;;
	esac

	echo "::endgroup::"
}

function set_test_cluster_namespace() {
	# Delete any spurious tests namespace that was left behind
	echo "Deleting test namespace ${TEST_CLUSTER_NAMESPACE}"
	kubectl delete namespace "${TEST_CLUSTER_NAMESPACE}" &> /dev/null || true

	# Create a new namespace for the tests and switch to it
	kubectl apply -f "${kubernetes_dir}/runtimeclass_workloads/tests-namespace.yaml"
	kubectl config set-context --current --namespace="${TEST_CLUSTER_NAMESPACE}"
}

function set_default_cluster_namespace() {
	kubectl config set-context --current --namespace=default
}

function delete_test_cluster_namespace() {
	echo "Deleting test namespace ${TEST_CLUSTER_NAMESPACE}"
	kubectl delete namespace "${TEST_CLUSTER_NAMESPACE}"
	set_default_cluster_namespace
}

function delete_test_runners(){
	echo "Delete test scripts"
	local scripts_names=( "run_kubernetes_tests.sh" "run_kubernetes_nv_tests.sh" "bats" )
	for script_name in "${scripts_names[@]}"; do
		pids=$(pgrep -f "${script_name}")
		if [[ -n "${pids}" ]]; then
			echo "${pids}" | xargs sudo kill -SIGTERM >/dev/null 2>&1 || true
		fi
	done
}

# Logs of the containers that exited non-zero, which is what a reader of this
# dump is after. A CI log is truncated from the end and the bulk dumps below run
# to hundreds of lines per pod, so these come first or they are the ones lost.
function dump_failed_container_logs() {
	local ns="${1}"
	local selector="${2}"
	local pods=()
	local pod
	local container
	local exit_code

	read -r -a pods <<< "$(kubectl -n "${ns}" get pods -l "${selector}" \
		-o jsonpath='{.items[*].metadata.name}' 2>/dev/null)"

	for pod in "${pods[@]}"; do
		[[ -n "${pod}" ]] || continue
		while read -r container exit_code; do
			# Empty for a container that never terminated.
			[[ "${exit_code}" =~ ^[0-9]+$ && "${exit_code}" -ne 0 ]] || continue
			echo "-- ${pod}/${container} (exit ${exit_code}) --"
			kubectl -n "${ns}" logs "${pod}" -c "${container}" \
				--tail=-1 --timestamps 2>/dev/null || true
		done < <(kubectl -n "${ns}" get pod "${pod}" -o jsonpath\
='{range .status.initContainerStatuses[*]}{.name}{" "}{.state.terminated.exitCode}{"\n"}{end}{range .status.containerStatuses[*]}{.name}{" "}{.state.terminated.exitCode}{"\n"}{end}' \
			2>/dev/null)
	done
}

# A failed job-mode install only surfaces as "BackoffLimitExceeded" in the helm
# output; the reason lives in the dispatcher and per-node Job pod logs.
# Best-effort throughout, so it never masks the original failure.
function dump_kata_deploy_diagnostics() {
	local deployment_mode="${1:-daemonset}"
	local context="${2:-}"
	local ns="kube-system"
	# kubectl logs -l silently drops pods past its default of 5.
	local max_log_requests=50

	echo "::group::kata-deploy diagnostics${context:+ - ${context}}"

	echo "== nodes =="
	kubectl get nodes -o wide --show-labels || true

	echo "== recent events (${ns}) =="
	kubectl -n "${ns}" get events --sort-by=.lastTimestamp 2>/dev/null | tail -n 100 || true

	if [[ "${deployment_mode}" == "job" ]]; then
		echo "== kata-deploy Jobs (dispatchers + per-node) =="
		kubectl -n "${ns}" get jobs -l app.kubernetes.io/name=kata-deploy -o wide || true
		echo "== kata-deploy Pods =="
		kubectl -n "${ns}" get pods -l app.kubernetes.io/name=kata-deploy -o wide || true
		echo "== logs of failed kata-deploy containers =="
		dump_failed_container_logs "${ns}" "app.kubernetes.io/name=kata-deploy"
		echo "== describe kata-deploy Jobs =="
		kubectl -n "${ns}" describe jobs -l app.kubernetes.io/name=kata-deploy || true
		echo "== describe kata-deploy Pods =="
		kubectl -n "${ns}" describe pods -l app.kubernetes.io/name=kata-deploy || true
		echo "== dispatcher logs (install + cleanup) =="
		kubectl -n "${ns}" logs -l kata-deploy/dispatcher --all-containers --prefix \
			--tail=-1 --timestamps --max-log-requests="${max_log_requests}" 2>/dev/null || true
		echo "== per-node Job logs (current) =="
		kubectl -n "${ns}" logs -l app.kubernetes.io/name=kata-deploy --all-containers --prefix \
			--tail=-1 --timestamps --max-log-requests="${max_log_requests}" 2>/dev/null || true
		echo "== per-node Job logs (previous) =="
		kubectl -n "${ns}" logs -l app.kubernetes.io/name=kata-deploy --all-containers --prefix \
			--previous --tail=-1 --timestamps --max-log-requests="${max_log_requests}" 2>/dev/null || true
	else
		echo "== kata-deploy DaemonSet =="
		kubectl -n "${ns}" get ds -l name=kata-deploy -o wide || true
		kubectl -n "${ns}" describe ds -l name=kata-deploy || true
		echo "== kata-deploy Pods =="
		kubectl -n "${ns}" get pods -l name=kata-deploy -o wide || true
		echo "== logs of failed kata-deploy containers =="
		dump_failed_container_logs "${ns}" "name=kata-deploy"
		kubectl -n "${ns}" describe pods -l name=kata-deploy || true
		echo "== kata-deploy logs (current) =="
		kubectl -n "${ns}" logs -l name=kata-deploy --all-containers --prefix \
			--tail=-1 --timestamps --max-log-requests="${max_log_requests}" 2>/dev/null || true
		echo "== kata-deploy logs (previous) =="
		kubectl -n "${ns}" logs -l name=kata-deploy --all-containers --prefix \
			--previous --tail=-1 --timestamps --max-log-requests="${max_log_requests}" 2>/dev/null || true
	fi

	echo "::endgroup::"
}

function install_watchable_volume_tools() {
	local -a packages=()

	is_watchable_volume_image_runtime_class || return 0
	command -v veritysetup >/dev/null || packages+=(cryptsetup-bin)
	# Keep testing nodeBinaries for the EROFS snapshotter.
	if [[ "${SNAPSHOTTER}" != "erofs" ]] && ! command -v mkfs.erofs >/dev/null; then
		packages+=(erofs-utils)
	fi
	if (( ${#packages[@]} > 0 )); then
		apt_get_update || return 1
		sudo -A apt-get -y install --no-install-recommends "${packages[@]}" || return 1
	fi
}

function helm_helper() {
	local max_tries
	local interval
	local i
	local values_yaml

	ensure_yq
	ensure_helm

	# NFD is vendored under charts/*.tgz; no helm dependency fetch needed.

	# Create temporary values file for customization
	# Start with values.yaml, which enables the shims that need no particular
	# snapshotter or hardware. The shims that do need one ship in a
	# try-kata-*.values.yaml profile instead, so pick that as the base when the
	# hypervisor under test is one of them - the profile is what sets up its
	# snapshotter and CRI configuration.
	values_yaml=$(mktemp -t values_yaml.XXXXXX)

	# Determine which values file to use as base
	local base_values_file="${helm_chart_dir}/values.yaml"
	if [[ -n "${KATA_HYPERVISOR}" ]]; then
		case "${KATA_HYPERVISOR}" in
			*nvidia-cpu*)
				# Use NVIDIA CPU example file
				if [[ -f "${helm_chart_dir}/try-kata-nvidia-cpu.values.yaml" ]]; then
					base_values_file="${helm_chart_dir}/try-kata-nvidia-cpu.values.yaml"
				fi
				;;
			*nvidia-gpu*)
				# Use NVIDIA GPU example file
				if [[ -f "${helm_chart_dir}/try-kata-nvidia-gpu.values.yaml" ]]; then
					base_values_file="${helm_chart_dir}/try-kata-nvidia-gpu.values.yaml"
				fi
				;;
			*)
				# Use TEE example file for confidential computing hypervisors
				if is_confidential_runtime_class "${KATA_HYPERVISOR}"; then
					if [[ -f "${helm_chart_dir}/try-kata-tee.values.yaml" ]]; then
						base_values_file="${helm_chart_dir}/try-kata-tee.values.yaml"
					fi
				# Firecracker reads images from devmapper, and its profile is
				# what maps the shim to that snapshotter.
				elif is_firecracker_hypervisor "${KATA_HYPERVISOR}"; then
					if [[ -f "${helm_chart_dir}/try-kata-fc.values.yaml" ]]; then
						base_values_file="${helm_chart_dir}/try-kata-fc.values.yaml"
					fi
				fi
				;;
		esac
	fi

	# Copy the base values file to the temporary file
	cp "${base_values_file}" "${values_yaml}"

	local canary_drop_in="[runtime]"
	if [[ "${KATA_TEST_GUEST_FILE_MOUNTS:-false}" == "true" ]]; then
		canary_drop_in+=$'\nenable_guest_file_mounts = true'
	fi
	if [[ "${KATA_TEST_WATCHABLE_VOLUME_IMAGES:-false}" == "true" ]]; then
		canary_drop_in+=$'\nenable_watchable_volume_images = true'
	fi
	if [[ "${canary_drop_in}" != "[runtime]" ]]; then
		[[ "${KATA_HYPERVISOR}" == "qemu-coco-dev-runtime-rs" ]] || \
			die "The guest volume CI canary requires qemu-coco-dev-runtime-rs"
		KATA_CANARY_DROP_IN="${canary_drop_in}"$'\n' \
			yq -i '.shims.qemu-coco-dev-runtime-rs.dropIn = strenv(KATA_CANARY_DROP_IN)' "${values_yaml}" || return 1
	fi

	# Enable node-feature-discovery deployment
	yq -i ".node-feature-discovery.enabled = true" "${values_yaml}"

	# GPU runners provide NFD as part of their device provisioning setup.
	if [[ "${KATA_HYPERVISOR}" == *"nvidia-gpu"* ]]; then
		yq -i ".node-feature-discovery.enabled = false" "${values_yaml}"
		yq -i ".runtimeClasses.createDefault = true" "${values_yaml}"
	fi

	# Azure CLH jobs run on CBL-Mariner AKS nodes; keep NFD disabled to avoid
	# virtualization gating preventing kata-deploy pod creation.
	if [[ "${KATA_HYPERVISOR}" == *azure* ]]; then
		yq -i ".node-feature-discovery.enabled = false" "${values_yaml}"
	fi

	if [[ -z "${HELM_IMAGE_REFERENCE}" ]]; then
		die "HELM_IMAGE_REFERENCE environment variable cannot be empty."
	fi
	yq -i ".image.reference = \"${HELM_IMAGE_REFERENCE}\"" "${values_yaml}"

	if [[ -z "${HELM_IMAGE_TAG}" ]]; then
		die "HELM_IMAGE_TAG environment variable cannot be empty."
	fi
	yq -i ".image.tag = \"${HELM_IMAGE_TAG}\"" "${values_yaml}"

	# Guessing wrong makes the wait below expect something the release never
	# creates, so take the chart default rather than assuming one.
	local deployment_mode
	deployment_mode="$(yq -r '.deploymentMode // ""' "${values_yaml}")"
	if [[ -z "${deployment_mode}" ]]; then
		deployment_mode="$(yq -r '.deploymentMode' "${helm_chart_dir}/values.yaml")"
	fi

	# No node-selection override is needed for "job" mode: with an empty
	# nodeSelector the dispatcher targets every node whose taints the install
	# tolerates, which is exactly the set a DaemonSet would land on. Our
	# single-node CI clusters keep that node schedulable (deploy_vanilla_k8s
	# untaints it, k3s/k0s --single never taint it), so it is selected in both
	# deployment modes without any special casing.

	[[ -n "${HELM_K8S_DISTRIBUTION}" ]] && yq -i ".k8sDistribution = \"${HELM_K8S_DISTRIBUTION}\"" "${values_yaml}"

	if [[ "${HELM_DEFAULT_INSTALLATION}" = "false" ]]; then
		# Disable all shims at once, then enable only the ones specified in HELM_SHIMS
		yq -i ".shims.disableAll = true" "${values_yaml}"

		# Use new structured format
		if [[ -n "${HELM_DEBUG}" ]]; then
			if [[ "${HELM_DEBUG}" == "true" ]]; then
				yq -i ".debug = true" "${values_yaml}"
			else
				yq -i ".debug = false" "${values_yaml}"
			fi
		fi

		# Deploy the devkit debug extension + per-shim kata-<shim>-devkit
		# RuntimeClasses (only effective together with debug).
		if [[ -n "${HELM_DEVKIT}" ]]; then
			if [[ "${HELM_DEVKIT}" == "true" ]]; then
				yq -i ".devkit = true" "${values_yaml}"
			else
				yq -i ".devkit = false" "${values_yaml}"
			fi
		fi

		# Configure shims using new structured format
		if [[ -n "${HELM_SHIMS}" ]]; then
			# HELM_SHIMS is a space-separated list of shim names
			# Enable each shim and set supported architectures
			# TEE shims that need defaults unset (will be set based on env vars)
			# shellcheck disable=SC2034
			tee_shims="qemu-se qemu-se-runtime-rs qemu-snp qemu-snp-runtime-rs qemu-tdx qemu-tdx-runtime-rs qemu-coco-dev qemu-coco-dev-runtime-rs qemu-nvidia-gpu-snp qemu-nvidia-gpu-tdx"

			for shim in ${HELM_SHIMS}; do
				# Determine supported architectures based on shim name
				# Most shims support amd64 and arm64, some have specific arch requirements
				yq -i ".shims.${shim}.enabled = true" "${values_yaml}"

				if is_se_hypervisor "${shim}"; then
					yq -i ".shims.${shim}.supportedArches = [\"s390x\"]" "${values_yaml}"
				elif is_snp_hypervisor "${shim}" || is_tdx_hypervisor "${shim}" || is_confidential_gpu_hypervisor "${shim}"; then
					yq -i ".shims.${shim}.supportedArches = [\"amd64\"]" "${values_yaml}"
				# Firecracker is built for amd64 only, which is what
				# try-kata-fc.values.yaml says; without this the fallback
				# below would widen it to every architecture.
				elif is_firecracker_hypervisor "${shim}"; then
					yq -i ".shims.${shim}.supportedArches = [\"amd64\"]" "${values_yaml}"
				# qemu-coco-dev-runtime-rs is checked explicitly because
				# qemu-coco-dev (Go runtime) does not support arm64.
				elif [[ "${shim}" == "qemu-runtime-rs" ]]; then
					yq -i ".shims.${shim}.supportedArches = [\"amd64\", \"arm64\", \"s390x\", \"ppc64le\"]" "${values_yaml}"
				elif [[ "${shim}" == "qemu-coco-dev-runtime-rs" ]]; then
					yq -i ".shims.${shim}.supportedArches = [\"amd64\", \"arm64\", \"s390x\"]" "${values_yaml}"
				elif is_non_tee_hypervisor "${shim}"; then
					yq -i ".shims.${shim}.supportedArches = [\"amd64\", \"s390x\"]" "${values_yaml}"
				elif is_nvidia_hypervisor "${shim}"; then
					yq -i ".shims.${shim}.supportedArches = [\"amd64\", \"arm64\"]" "${values_yaml}"
				else
					# Default: support amd64, arm64, s390x, ppc64le
					yq -i ".shims.${shim}.supportedArches = [\"amd64\", \"arm64\", \"s390x\", \"ppc64le\"]" "${values_yaml}"
				fi

				# Explicitly unset defaults for TEE shims - these will be set based on env vars:
				# - snapshotter: nydus if HELM_SNAPSHOTTER_HANDLER_MAPPING is set
				# - forceGuestPull: true if HELM_EXPERIMENTAL_FORCE_GUEST_PULL is set
				# - guestPull: true if HELM_PULL_TYPE_MAPPING contains guest-pull
				if is_confidential_runtime_class "${shim}" || is_confidential_gpu_hypervisor "${shim}"; then
					yq -i ".shims.${shim}.containerd.snapshotter = \"\"" "${values_yaml}"
					yq -i ".shims.${shim}.containerd.forceGuestPull = false" "${values_yaml}"
					yq -i ".shims.${shim}.crio.guestPull = false" "${values_yaml}"
				fi
			done
		fi

		# Set default shim per architecture
		if [[ -n "${HELM_DEFAULT_SHIM}" ]]; then
			# Set for all architectures (can be overridden per-arch if needed)
			yq -i ".defaultShim.amd64 = \"${HELM_DEFAULT_SHIM}\"" "${values_yaml}"
			yq -i ".defaultShim.arm64 = \"${HELM_DEFAULT_SHIM}\"" "${values_yaml}"
			yq -i ".defaultShim.s390x = \"${HELM_DEFAULT_SHIM}\"" "${values_yaml}"
			yq -i ".defaultShim.ppc64le = \"${HELM_DEFAULT_SHIM}\"" "${values_yaml}"
		fi

		# Configure snapshotter setup using new structured format
		# Note: snapshotter.setup (global) is separate from containerd.snapshotter (per-shim)
		# Always unset first to clear any defaults from base file
		yq -i ".snapshotter.setup = []" "${values_yaml}"

		if [[ -n "${HELM_EXPERIMENTAL_SETUP_SNAPSHOTTER}" ]]; then
			# Convert space-separated or comma-separated list to YAML array
			IFS=', ' read -ra snapshotter_list <<< "${HELM_EXPERIMENTAL_SETUP_SNAPSHOTTER}"
			for snapshotter in "${snapshotter_list[@]}"; do
				yq -i ".snapshotter.setup += [\"${snapshotter}\"]" "${values_yaml}"
			done
		fi

		# The node has no erofs-utils of its own; see deploy_k8s.
		if [[ "${SNAPSHOTTER}" == "erofs" ]]; then
			yq -i ".nodeBinaries[\"erofs-utils\"].image = \"${EROFS_UTILS_IMAGE}\"" "${values_yaml}"
			yq -i ".nodeBinaries[\"erofs-utils\"].binaries = [\"mkfs.erofs\", \"dump.erofs\", \"fsck.erofs\"]" "${values_yaml}"
		fi

		if [[ -n "${EROFS_SNAPSHOTTER_MODE}" ]]; then
			if [[ "${SNAPSHOTTER}" != "erofs" ]]; then
				die "EROFS_SNAPSHOTTER_MODE is only supported with SNAPSHOTTER=erofs"
			fi

			case "${EROFS_SNAPSHOTTER_MODE}" in
				disk | memory) ;;
				*)
					die "Unsupported EROFS_SNAPSHOTTER_MODE: ${EROFS_SNAPSHOTTER_MODE}"
					;;
			esac

			# Propagate rw-layer backing mode to kata-deploy.
			yq -i ".snapshotter.erofsSnapshotterMode = \"${EROFS_SNAPSHOTTER_MODE}\"" "${values_yaml}"
		fi

		# EROFS dm-verity (lower-layer integrity via device-mapper).
		# Independent of rwlayer backing (disk/memory); works with both.
		if [[ "${EROFS_DMVERITY:-}" == "dmverity" ]]; then
			if [[ "${SNAPSHOTTER}" != "erofs" ]]; then
				die "EROFS_DMVERITY is only supported with SNAPSHOTTER=erofs"
			fi
			yq -i '.snapshotter.erofsDmverity = true' "${values_yaml}"
		fi

		# EROFS merge mode ("merged" default, or "unmerged"). This is orthogonal
		# to EROFS_SNAPSHOTTER_MODE (which controls default_size): it controls
		# whether containerd merges layers into a single fsmeta.erofs (merged,
		# runtime-rs only) or keeps per-layer layer.erofs (unmerged, required by
		# the Go runtime).
		if [[ -n "${EROFS_MERGE_MODE}" ]]; then
			if [[ "${SNAPSHOTTER}" != "erofs" ]]; then
				die "EROFS_MERGE_MODE is only supported with SNAPSHOTTER=erofs"
			fi

			case "${EROFS_MERGE_MODE}" in
				merged|unmerged) ;;
				*)
					die "Unsupported EROFS_MERGE_MODE: ${EROFS_MERGE_MODE}"
					;;
			esac

			yq -i ".snapshotter.erofsMergeMode = \"${EROFS_MERGE_MODE}\"" "${values_yaml}"
		fi

		if [[ -z "${HELM_SHIMS}" ]]; then
			die "A list of shims is expected but none was provided"
		fi

		# Convert simple format to per-shim format for all enabled shims
		# HELM_ALLOWED_HYPERVISOR_ANNOTATIONS: if not in per-shim format (no colon), convert to per-shim format
		# Output format: "qemu:foo,bar clh:foo" (space-separated entries, each with shim:annotations where annotations are comma-separated)
		# Example: "foo bar" with shim "qemu-tdx" -> "qemu-tdx:foo,bar"
		if [[ -n "${HELM_ALLOWED_HYPERVISOR_ANNOTATIONS}" && "${HELM_ALLOWED_HYPERVISOR_ANNOTATIONS}" != *:* ]]; then
			# Simple format: convert to per-shim format for all enabled shims
			# "default_vcpus" -> "qemu-tdx:default_vcpus" (single shim)
			# "image kernel default_vcpus" -> "qemu-tdx:image,kernel,default_vcpus" (single shim)
			# "default_vcpus" -> "qemu-tdx:default_vcpus qemu-snp:default_vcpus" (multiple shims)
			local converted_annotations=""
			for shim in ${HELM_SHIMS}; do
				if [[ -n "${converted_annotations}" ]]; then
					converted_annotations+=" "
				fi
				# Convert space-separated to comma-separated: "foo bar" -> "foo,bar"
				local annotations_comma
			annotations_comma="${HELM_ALLOWED_HYPERVISOR_ANNOTATIONS// /,}"
				converted_annotations+="${shim}:${annotations_comma}"
			done
			HELM_ALLOWED_HYPERVISOR_ANNOTATIONS="${converted_annotations}"
		fi

		# HELM_AGENT_HTTPS_PROXY: if not in per-shim format (no equals), convert to per-shim format
		if [[ -n "${HELM_AGENT_HTTPS_PROXY}" && "${HELM_AGENT_HTTPS_PROXY}" != *=* ]]; then
			# Simple format: convert to per-shim format for all enabled shims
			# "http://proxy:8080" -> "qemu-tdx=http://proxy:8080;qemu-snp=http://proxy:8080"
			local converted_proxy=""
			for shim in ${HELM_SHIMS}; do
				if [[ -n "${converted_proxy}" ]]; then
					converted_proxy+=";"
				fi
				converted_proxy+="${shim}=${HELM_AGENT_HTTPS_PROXY}"
			done
			HELM_AGENT_HTTPS_PROXY="${converted_proxy}"
		fi

		# HELM_AGENT_NO_PROXY: if not in per-shim format (no equals), convert to per-shim format
		if [[ -n "${HELM_AGENT_NO_PROXY}" && "${HELM_AGENT_NO_PROXY}" != *=* ]]; then
			# Simple format: convert to per-shim format for all enabled shims
			# "localhost,127.0.0.1" -> "qemu-tdx=localhost,127.0.0.1;qemu-snp=localhost,127.0.0.1"
			local converted_noproxy=""
			for shim in ${HELM_SHIMS}; do
				if [[ -n "${converted_noproxy}" ]]; then
					converted_noproxy+=";"
				fi
				converted_noproxy+="${shim}=${HELM_AGENT_NO_PROXY}"
			done
			HELM_AGENT_NO_PROXY="${converted_noproxy}"
		fi

		# Set allowed hypervisor annotations (now in per-shim format)
		# Format: "qemu-tdx:default_vcpus qemu-snp:default_vcpus" (space-separated, colon-separated shim:annotations)
		if [[ -n "${HELM_ALLOWED_HYPERVISOR_ANNOTATIONS}" ]]; then
			# Parse space-separated annotations and set values for matching shims
			IFS=' ' read -ra annotations <<< "${HELM_ALLOWED_HYPERVISOR_ANNOTATIONS}"
			for m in "${annotations[@]}"; do
				# Check if this mapping has a colon (shim-specific)
				if [[ "${m}" == *:* ]]; then
					# Shim-specific mapping like "qemu:foo,bar"
					local shim="${m%:*}"
					local value="${m#*:}"

					# Convert comma-separated list to YAML array
					IFS=',' read -ra final_annotations <<< "${value}"
					yq -i ".shims.${shim}.allowedHypervisorAnnotations = []" "${values_yaml}"
					for annotation in "${final_annotations[@]}"; do
						# Trim whitespace
						annotation=$(echo "${annotation}" | sed 's/^[[:space:]]//;s/[[:space:]]$//')
						if [[ -n "${annotation}" ]]; then
							yq -i ".shims.${shim}.allowedHypervisorAnnotations += [\"${annotation}\"]" "${values_yaml}"
						fi
					done
				fi
			done
		fi

		if [[ -n "${HELM_EXTRA_POD_ANNOTATIONS}" ]]; then
			yq -i '.containerd.extraPodAnnotations = []' "${values_yaml}"
			IFS=',' read -ra extra_annotations <<< "${HELM_EXTRA_POD_ANNOTATIONS}"
			for annotation in "${extra_annotations[@]}"; do
				annotation=$(echo "${annotation}" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')
				if [[ -n "${annotation}" ]]; then
					yq -i ".containerd.extraPodAnnotations += [\"${annotation}\"]" "${values_yaml}"
				fi
			done
		fi

		# Set agent proxy settings (now in per-shim format)
		# Format: "qemu-tdx=http://proxy:8080;qemu-snp=http://proxy:8080" (semicolon-separated "shim=proxy" mappings)
		if [[ -n "${HELM_AGENT_HTTPS_PROXY}" ]]; then
			# Parse semicolon-separated "shim=proxy" mappings and set values for matching shims
			IFS=';' read -ra proxy_mappings <<< "${HELM_AGENT_HTTPS_PROXY}"
			for mapping in "${proxy_mappings[@]}"; do
				local shim="${mapping%%=*}"
				local value="${mapping#*=}"
				yq -i ".shims.${shim}.agent.httpsProxy = \"${value}\"" "${values_yaml}"
			done
		fi

		if [[ -n "${HELM_AGENT_NO_PROXY}" ]]; then
			# Parse semicolon-separated "shim=no_proxy" mappings and set values for matching shims
			IFS=';' read -ra noproxy_mappings <<< "${HELM_AGENT_NO_PROXY}"
			for mapping in "${noproxy_mappings[@]}"; do
				local shim="${mapping%%=*}"
				local value="${mapping#*=}"
				yq -i ".shims.${shim}.agent.noProxy = \"${value}\"" "${values_yaml}"
			done
		fi

		# Set snapshotter handler mapping (format: "shim:snapshotter")
		if [[ -n "${HELM_SNAPSHOTTER_HANDLER_MAPPING}" ]]; then
			# Parse format "shim:snapshotter" or "shim1:snapshotter1,shim2:snapshotter2"
			IFS=',' read -ra mappings <<< "${HELM_SNAPSHOTTER_HANDLER_MAPPING}"
			for mapping in "${mappings[@]}"; do
				shim="${mapping%%:*}"
				snapshotter="${mapping##*:}"
				yq -i ".shims.${shim}.containerd.snapshotter = \"${snapshotter}\"" "${values_yaml}"
				# When using a snapshotter (like nydus), ensure forceGuestPull is false
				# to prevent EXPERIMENTAL_FORCE_GUEST_PULL from being incorrectly set
				yq -i ".shims.${shim}.containerd.forceGuestPull = false" "${values_yaml}"
			done
		fi

		# Set pull type mapping (format: "shim:pullType")
		if [[ -n "${HELM_PULL_TYPE_MAPPING}" ]]; then
			# Parse format "shim:pullType" or "shim1:pullType1,shim2:pullType2"
			IFS=',' read -ra mappings <<< "${HELM_PULL_TYPE_MAPPING}"
			for mapping in "${mappings[@]}"; do
				shim="${mapping%%:*}"
				pull_type="${mapping##*:}"
				if [[ "${pull_type}" == "guest-pull" ]]; then
					# PULL_TYPE_MAPPING with guest-pull only sets crio.guestPull.
					yq -i ".shims.${shim}.crio.guestPull = true" "${values_yaml}"
				else
					echo "WARN: Unsupported pull type '${pull_type}' for shim '${shim}' in HELM_PULL_TYPE_MAPPING."
				fi
			done
		fi

		# Set experimental force guest pull (if set to shim name, enable it)
		if [[ "${HELM_EXPERIMENTAL_FORCE_GUEST_PULL}" ]]; then
			# Parse format "shim1,shim2,..."
			IFS=',' read -ra shims <<< "${HELM_EXPERIMENTAL_FORCE_GUEST_PULL}"
			for shim in "${shims[@]}"; do
				yq -i ".shims.${shim}.containerd.forceGuestPull = true" "${values_yaml}"
				# When using EXPERIMENTAL_FORCE_GUEST_PULL, ensure a snapshotter (like nydus) is not set,
				# to prevent the snapshotter from being incorrectly set
				yq -i ".shims.${shim}.containerd.snapshotter = \"\"" "${values_yaml}"
			done
		fi

		[[ -n "${HELM_CREATE_RUNTIME_CLASSES}" ]] && yq -i ".runtimeClasses.enabled = ${HELM_CREATE_RUNTIME_CLASSES}" "${values_yaml}"
		[[ -n "${HELM_CREATE_DEFAULT_RUNTIME_CLASS}" ]] && yq -i ".runtimeClasses.createDefault = ${HELM_CREATE_DEFAULT_RUNTIME_CLASS}" "${values_yaml}"

	fi

	# Enable verification during deployment if HELM_VERIFY_DEPLOYMENT is set
	# Creates a simple verification pod that runs with the Kata runtime
	local helm_set_file_args=""
	if [[ "${HELM_VERIFY_DEPLOYMENT}" == "true" ]]; then
		# Determine runtime class from HELM_DEFAULT_SHIM, otherwise fall back to
		# the chart's default shim (Rust runtime since the 4.0 release).
		local runtime_class="kata-qemu-runtime-rs"
		if [[ -n "${HELM_DEFAULT_SHIM}" ]]; then
			runtime_class="kata-${HELM_DEFAULT_SHIM}"
		fi

		local verification_yaml
		verification_yaml=$(mktemp)
		cat > "${verification_yaml}" << 'VERIFICATION_POD_EOF'
apiVersion: v1
kind: Pod
metadata:
  name: kata-deploy-verify
spec:
  runtimeClassName: RUNTIME_CLASS_PLACEHOLDER
  restartPolicy: Never
  nodeSelector:
    katacontainers.io/kata-runtime: "true"
  containers:
    - name: verify
      image: quay.io/kata-containers/alpine-bash-curl:latest
      imagePullPolicy: Always
      command:
        - sh
        - -c
        - |
          echo "=== Kata Verification ==="
          echo "Kernel: $(uname -r)"
          echo "SUCCESS: Pod running with Kata runtime"
VERIFICATION_POD_EOF
		# Replace runtime class placeholder
		sed -i "s|RUNTIME_CLASS_PLACEHOLDER|${runtime_class}|g" "${verification_yaml}"
		echo "Enabling deployment verification with runtimeClass: ${runtime_class}"
		helm_set_file_args="--set-file verification.pod=${verification_yaml}"
		# Clean up temp file on exit
		trap 'rm -f '"${verification_yaml}"'' EXIT
	fi

	echo "::group::Final kata-deploy manifests used in the test"
	cat "${values_yaml}"
	echo ""
	# ${helm_set_file_args} is intentionally left unquoted
	# shellcheck disable=SC2086
	helm template "${helm_chart_dir}" --values "${values_yaml}" ${helm_set_file_args} --namespace kube-system
	[[ "$(yq .image.reference "${values_yaml}")" = "${HELM_IMAGE_REFERENCE}" ]] || die "Failed to set image reference"
	[[ "$(yq .image.tag "${values_yaml}")" = "${HELM_IMAGE_TAG}" ]] || die "Failed to set image tag"
	echo "::endgroup::"

	install_watchable_volume_tools || return 1

	# A failed dispatcher hook leaves the release non-deployed, after which
	# `helm upgrade --install` refuses with `no deployed releases`. Deleting only
	# the v1 secret is not enough once more than one revision exists. Skip hooks:
	# the pre-delete dispatcher may be broken too, and a fresh install re-applies
	# node state anyway.
	if helm status kata-deploy -n kube-system >/dev/null 2>&1; then
		echo "Found a leftover kata-deploy release; removing it before install"
		helm uninstall kata-deploy -n kube-system --no-hooks || true
	fi
	kubectl delete secret -n kube-system -l "owner=helm,name=kata-deploy" 2>/dev/null || true

	max_tries=3
	interval=10
	i=0

	# Retry loop for helm install to prevent transient failures due to instantly unreachable cluster
	set +e # Disable immediate exit on failure
	while true; do
		# ${helm_set_file_args} is intentionally left unquoted
		# shellcheck disable=SC2086
		helm upgrade --install kata-deploy "${helm_chart_dir}" --values "${values_yaml}" ${helm_set_file_args} --namespace kube-system --debug
		ret=${?}
		if [[ ${ret} -eq 0 ]]; then
			echo "Helm install succeeded!"
			break
		fi
		# Last chance: hook-delete-policy before-hook-creation means the retry
		# deletes the failed dispatcher Job, and its pod logs with it.
		dump_kata_deploy_diagnostics "${deployment_mode}" "helm upgrade failed (exit ${ret}), attempt $((i+1)) of ${max_tries}"
		i=$((i+1))
		if [[ ${i} -lt ${max_tries} ]]; then
			echo "Retrying after ${interval} seconds (Attempt ${i} of ${max_tries})"
		else
			break
		fi
		sleep "${interval}"
	done
	set -e # Re-enable immediate exit on failure
	if [[ ${i} -ge ${max_tries} ]]; then
		echo "ERROR: Failed to deploy kata-deploy after ${max_tries} tries"
		return 1
	fi

	if [[ "${deployment_mode}" == "job" ]]; then
		# In "job" mode there is no always-on DaemonSet: the dispatcher runs as a
		# blocking post-install hook and fans out one per-node install Job, so by
		# the time `helm upgrade --install` returns the install pipeline has run.
		# The final stage labels the node, so wait until at least one node carries
		# the kata-runtime label as the "install complete" signal.
		echo "deploymentMode=job: waiting for per-node install Jobs to label the node(s)"

		# Grab it now, not on failure: job.ttlSecondsAfterFinished collects the
		# dispatcher Job, log included, long before this wait times out.
		echo "::group::kata-deploy install dispatcher log"
		kubectl_retry -n kube-system logs -l kata-deploy/dispatcher=install --tail=-1 --timestamps 2>/dev/null || true
		echo "::endgroup::"

		local label_wait_deadline=$((SECONDS + KATA_DEPLOY_WAIT_TIMEOUT))
		while true; do
			if [[ -n "$(kubectl get nodes -l katacontainers.io/kata-runtime=true -o name 2>/dev/null)" ]]; then
				break
			fi
			if (( SECONDS >= label_wait_deadline )); then
				echo "ERROR: Timed out waiting for kata-deploy install Jobs to label any node"
				dump_kata_deploy_diagnostics "${deployment_mode}" "timed out waiting for a node to be labeled"
				return 1
			fi
			sleep 5
		done

		echo "::group::kata-deploy job-mode logs (current)"
		kubectl_retry -n kube-system get jobs -l app.kubernetes.io/name=kata-deploy -o wide || true
		kubectl_retry -n kube-system logs -l app.kubernetes.io/name=kata-deploy --all-containers --tail=-1 --timestamps 2>/dev/null || true
		echo "::endgroup::"
	else
		# helm --wait is ineffective for single-node clusters with maxUnavailable=1
		# (the DaemonSet is considered ready with 0 ready pods). First wait until at
		# least one kata-deploy pod exists, then wait on the pod readiness condition
		# instead — the readiness probe (/readyz) returns 200 only after install
		# completes (artifacts extracted, CRI restarted, node labeled).
		local pod_label_name="kata-deploy"
		local multi_install_suffix=""
		multi_install_suffix="$(yq -r '.env.multiInstallSuffix // ""' "${values_yaml}")"
		if [[ -n "${multi_install_suffix}" ]]; then
			pod_label_name="${pod_label_name}-${multi_install_suffix}"
		fi

		local pod_wait_deadline=$((SECONDS + KATA_DEPLOY_WAIT_TIMEOUT))
		while true; do
			if [[ -n "$(kubectl -n kube-system get pod -l "name=${pod_label_name}" -o name 2>/dev/null)" ]]; then
				break
			fi
			if (( SECONDS >= pod_wait_deadline )); then
				echo "ERROR: Timed out waiting for kata-deploy pod to be created"
				echo "::group::kata-deploy daemonset status (no pod created)"
				kubectl -n kube-system get ds -l "name=${pod_label_name}" -o wide || true
				kubectl -n kube-system describe ds -l "name=${pod_label_name}" || true
				echo "::endgroup::"
				return 1
			fi
			sleep 1
		done
		if ! kubectl -n kube-system wait pod -l "name=${pod_label_name}" --for=condition=Ready --timeout="${KATA_DEPLOY_WAIT_TIMEOUT}s"; then
			echo "::group::kata-deploy pod describe (install timed out)"
			kubectl -n kube-system describe pod -l "name=${pod_label_name}" || true
			echo "::endgroup::"
			echo "::group::kata-deploy logs (install timed out)"
			kubectl -n kube-system logs -l "name=${pod_label_name}" --all-containers --previous --tail=-1 --timestamps 2>/dev/null || true
			kubectl -n kube-system logs -l "name=${pod_label_name}" --all-containers --tail=-1 --timestamps 2>/dev/null || true
			echo "::endgroup::"
			return 1
		fi

		echo "::group::kata-deploy logs (current)"
		kubectl_retry -n kube-system logs -l "name=${pod_label_name}" --all-containers --tail=-1 --timestamps || true
		echo "::endgroup::"
		echo "::group::kata-deploy logs (previous)"
		kubectl_retry -n kube-system logs -l "name=${pod_label_name}" --all-containers --previous --tail=-1 --timestamps 2>/dev/null || true
		echo "::endgroup::"
	fi

	echo "::group::Runtime classes"
	kubectl_retry get runtimeclass
	echo "::endgroup::"
}
