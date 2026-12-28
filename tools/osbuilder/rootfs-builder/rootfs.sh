#!/usr/bin/env bash
#
# Copyright (c) 2018 Intel Corporation
#
# SPDX-License-Identifier: Apache-2.0

set -o errexit
set -o pipefail
set -o errtrace

[[ -n "${DEBUG}" ]] && set -x

script_name="${0##*/}"
script_dir="$(dirname "$(readlink -f "$0")")"
AGENT_VERSION=${AGENT_VERSION:-}
RUST_VERSION="null"
AGENT_BIN=${AGENT_BIN:-kata-agent}
AGENT_INIT=${AGENT_INIT:-no}
MEASURED_ROOTFS=${MEASURED_ROOTFS:-no}
KERNEL_MODULES_DIR=${KERNEL_MODULES_DIR:-""}
OSBUILDER_VERSION="unknown"
DOCKER_RUNTIME=${DOCKER_RUNTIME:-runc}
# GOPATH is used as a fallback location for yq (see scripts/lib.sh)
export GOPATH=${GOPATH:-${HOME}/go}
LIBC=${LIBC:-musl}
# The kata agent enables seccomp feature.
# However, it is not enforced by default: you need to enable that in the main configuration file.
SECCOMP=${SECCOMP:-"yes"}
SELINUX=${SELINUX:-"no"}
AGENT_POLICY=${AGENT_POLICY:-no}
AGENT_SOURCE_BIN=${AGENT_SOURCE_BIN:-""}
AGENT_TARBALL=${AGENT_TARBALL:-""}
GUEST_HOOKS_TARBALL="${GUEST_HOOKS_TARBALL:-}"
COCO_GUEST_COMPONENTS_TARBALL=${COCO_GUEST_COMPONENTS_TARBALL:-""}
CONFIDENTIAL_GUEST="${CONFIDENTIAL_GUEST:-no}"
PAUSE_IMAGE_TARBALL=${PAUSE_IMAGE_TARBALL:-""}
DNF_CONF=${DNF_CONF:-""}
DISTRO_REPO=${DISTRO_REPO:-""}
PKG_MANAGER=${PKG_MANAGER:-""}

lib_file="${script_dir}/../scripts/lib.sh"
# shellcheck source=../scripts/lib.sh
# shellcheck disable=SC1091
source "${lib_file}"

# A gated guest judges what a request asks for by its policy, so it gets one, and a strict one.
YAKUZA_VERDICT=${YAKUZA_VERDICT:-no}
YAKUZA_VERDICTD=${YAKUZA_VERDICTD:-""}
# A gated guest may also create containers only for a deploy that its owner signed.
YAKUZA_ADMISSION=${YAKUZA_ADMISSION:-no}
YAKUZA_OWNER=${YAKUZA_OWNER:-""}
default_policy_file="${script_dir}/../../../src/kata-opa/allow-all.rego"
if [[ "${YAKUZA_VERDICT}" == "yes" ]]; then
	AGENT_POLICY="yes"
	default_policy_file="${script_dir}/../../../src/yakuza/policy/agent-policy.rego"
fi

if [[ "${AGENT_POLICY}" == "yes" ]]; then
	agent_policy_file="$(readlink -f -v "${AGENT_POLICY_FILE:-"${default_policy_file}"}")"
fi

INSIDE_CONTAINER=${INSIDE_CONTAINER:-""}
IMAGE_REGISTRY=${IMAGE_REGISTRY:-""}
http_proxy=${http_proxy:-""}
https_proxy=${https_proxy:-""}
AGENT_POLICY_FILE=${AGENT_POLICY_FILE:-""}
GRACEFUL_EXIT=${GRACEFUL_EXIT:-""}
USE_DOCKER=${USE_DOCKER:-""}
USE_PODMAN=${USE_PODMAN:-""}
EXTRA_PKGS=${EXTRA_PKGS:-""}
REPO_URL=${REPO_URL:-""}
REPO_URL_X86_64=${REPO_URL_X86_64:-""}
REPO_COMPONENTS=${REPO_COMPONENTS:-""}

KBUILD_SIGN_PIN=${KBUILD_SIGN_PIN:-""}
NVIDIA_GPU_STACK=${NVIDIA_GPU_STACK:-""}
BUILD_VARIANT=${BUILD_VARIANT:-""}

# When set to "yes", build only the distro rootfs and skip the agent/systemd
# setup. Used to assemble shell/agent-less guest extension rootfses (e.g. the
# devkit debug extension) that ship no kata-agent.
ROOTFS_ONLY=${ROOTFS_ONLY:-""}

# All NVIDIA build variants (nvidia, nvidia-gpu, nvidia-gpu-confidential,
# nvidia-gpu-extension) are handled by the NVIDIA rootfs builder.
is_nvidia_variant() { [[ "${BUILD_VARIANT}" == "nvidia" || "${BUILD_VARIANT}" == "nvidia-"* ]]; }
is_nvidia_confidential_variant() { [[ "${BUILD_VARIANT}" == "nvidia-gpu-confidential" ]]; }

# shellcheck source=/dev/null
is_nvidia_variant && source "${script_dir}/nvidia/nvidia_rootfs.sh"

ARCH=${ARCH:-$(uname -m)}
stripping_tool="strip"

# The list of systemd units and files that are not needed in Kata Containers
readonly -a systemd_units=(
	"systemd-coredump@"
	"systemd-journald"
	"systemd-journald-dev-log"
	"systemd-journal-flush"
	"systemd-random-seed"
	"systemd-timesyncd"
	"systemd-tmpfiles-setup"
	"systemd-udevd"
	"systemd-udevd-control"
	"systemd-udevd-kernel"
	"systemd-udev-trigger"
	"systemd-update-utmp"
)

readonly -a systemd_files=(
	"systemd-bless-boot-generator"
	"systemd-fstab-generator"
	"systemd-getty-generator"
	"systemd-gpt-auto-generator"
	"systemd-tmpfiles-cleanup.timer"
)

typeset should_delete_unnecessary_files="no"

handle_error() {
	local exit_code="${?}"
	local line_number="${1:-}"
	echo "Failed at ${line_number}: ${BASH_COMMAND}"
	exit "${exit_code}"

}
trap 'handle_error $LINENO' ERR

# Default architecture
if [[ "${ARCH}" == "ppc64le" ]] || [[ "${ARCH}" == "s390x" ]]; then
	LIBC=gnu
	echo "WARNING: Forcing LIBC=gnu because ${ARCH} has no musl Rust target"
fi

# distro-specific config file
typeset -r CONFIG_SH="config.sh"

# Name of an optional distro-specific file which, if it exists, must implement the
# build_rootfs() function.
typeset -r LIB_SH="rootfs_lib.sh"

# rootfs distro name specified by the user
typeset distro=

# Absolute path to the rootfs root folder
typeset ROOTFS_DIR

# Absolute path in the rootfs to the "init" executable / symlink.
# Typically something like "${ROOTFS_DIR}/init
typeset init=

#$1: Error code if want to exit different to 0
usage()
{
	error="${1:-0}"
	cat <<EOF

Usage: ${script_name} [options] [DISTRO]

Build and setup a rootfs directory based on DISTRO OS, used to create
Kata Containers images or initramfs.

When no DISTRO is provided, an existing base rootfs at ROOTFS_DIR is provisioned
with the Kata specific components and configuration.

Supported DISTRO values:
$(get_distros | tr "\n" " ")

Options:
  -a <version>      Specify the agent version. Overrides the AGENT_VERSION
                    environment variable.
  -d                Delete unnecessary systemd units and files
  -h                Show this help message.
  -l                List the supported Linux distributions and exit immediately.
  -o <version>      Specify the version of osbuilder to embed in the rootfs
                    yaml description.
  -r <directory>    Specify the rootfs base directory. Overrides the ROOTFS_DIR
                    environment variable.
  -t DISTRO         Print the test configuration for DISTRO and exit
                    immediately.

Environment Variables:
AGENT_BIN           Name of the agent binary (used when running sanity checks on
                    the rootfs).
                    Default value: ${AGENT_BIN}

AGENT_INIT          When set to "yes", use ${AGENT_BIN} as init process in place
                    of systemd.
                    Default value: no

AGENT_POLICY_FILE   Path to the agent policy rego file to be set in the rootfs.
                    If defined, this overwrites the default setting of the
                    permissive policy file.
                    Default value: allow-all.rego, or src/yakuza/policy/agent-policy.rego
                    when YAKUZA_VERDICT is "yes"

AGENT_SOURCE_BIN    Path to the directory of agent binary.
                    If set, use the binary as agent but not build agent package.
                    AGENT_SOURCE_BIN and AGENT_TARBALL should never be used toghether.
                    Default value: <not set>

AGENT_TARBALL       Path to the kata-agent.tar.zst tarball to be unpacked inside the
                    rootfs.
                    If set, this will take the priority and will be used instead of
                    building the agent.
                    AGENT_SOURCE_BIN and AGENT_TARBALL should never be used toghether.
                    Default value: <not set>

AGENT_VERSION       Version of the agent to include in the rootfs.
                    Default value: ${AGENT_VERSION:-<not set>}

YAKUZA_VERDICT      When set to "yes", make a gated guest: the agent asks the Yakuza verdict
                    server about every request. Implies AGENT_POLICY. x86_64 only.
                    Default value: no

YAKUZA_VERDICTD     Path to the verdict server to install, built statically from
                    src/yakuza/verdictd. Required when YAKUZA_VERDICT is "yes".
                    Default value: <not set>

YAKUZA_ADMISSION    When set to "yes", the agent creates containers only for a deploy that the
                    owner named by YAKUZA_OWNER signed. Needs YAKUZA_VERDICT="yes".
                    Default value: no

YAKUZA_OWNER        Path to the owner file: one line with the authority and the ed25519 public
                    key, each as 64 hexadecimal digits. Required when YAKUZA_ADMISSION is "yes".
                    Default value: <not set>

ARCH                Target architecture (according to \`uname -m\`).
                    Default value: $(uname -m)

COCO_GUEST_COMPONENTS_TARBALL       Path to the kata-coco-guest-components.tar.zst tarball to be unpacked inside the
                                    rootfs.
                                    If set, the tarball will be unpacked onto the rootfs.
                                    Default value: <not set>

DISTRO_REPO         Use host repositories to install guest packages.
                    Default value: <not set>

DOCKER_RUNTIME      Docker runtime to use when USE_DOCKER is set.
                    Default value: runc

GRACEFUL_EXIT       If set, and if the DISTRO configuration specifies a
                    non-empty BUILD_CAN_FAIL variable, do not return with an
                    error code in case any of the build step fails.
                    This is used when running CI jobs, to tolerate failures for
                    specific distributions.
                    Default value: <not set>

IMAGE_REGISTRY      Hostname for the image registry used to pull down the rootfs
                    build image.
                    Default value: docker.io

KERNEL_MODULES_DIR  Path to a directory containing kernel modules to include in
                    the rootfs.
                    Default value: <empty>

LIBC                libc the agent is built against (gnu or musl).
                    Default value: ${LIBC} (varies with architecture)

PAUSE_IMAGE_TARBALL Path to the kata-static-pause-image.tar.zst tarball to be unpacked inside the
                    rootfs.
                    If set, the tarball will be unpacked onto the rootfs.
                    Default value: <not set>


ROOTFS_DIR          Path to the directory that is populated with the rootfs.
                    Default value: <${script_name} path>/rootfs-<DISTRO-name>

SECCOMP             When set to "no", the kata-agent is built without seccomp capability.
                    Default value: "yes"

SELINUX             When set to "yes", build the rootfs with the required packages to
                    enable SELinux in the VM.
                    Make sure the guest kernel is compiled with SELinux enabled.
                    Default value: "no"

USE_DOCKER          If set, build the rootfs inside a container (requires
                    Docker).
                    Default value: <not set>

USE_PODMAN          If set and USE_DOCKER not set, then build the rootfs inside
                    a podman container (requires podman).
                    Default value: <not set>

Refer to the Platform-OS Compatibility Matrix for more details on the supported
architectures:
https://github.com/kata-containers/kata-containers/tree/main/tools/osbuilder#platform-distro-compatibility-matrix

EOF
exit "${error}"
}

get_distros() {
	cdirs=$(find "${script_dir}" -maxdepth 1 -type d)
	find "${cdirs}" -maxdepth 1 -name "${CONFIG_SH}" -printf '%H\n' | while read -r dir; do
		basename "${dir}"
	done
}

get_test_config() {
	local -r distro="$1"
	[[ -z "${distro}" ]] && die "No distro name specified"

	local config="${script_dir}/${distro}/config.sh"
	# shellcheck source=/dev/null
	source "${config}"

	printf "INIT_PROCESS:\t\t%s\n" "${INIT_PROCESS:-}"
	printf "ARCH_EXCLUDE_LIST:\t\t%s\n" "${ARCH_EXCLUDE_LIST[@]:-}"
}

check_function_exist()
{
	function_name="$1"
	[[ "$(type -t "${function_name}")" == "function" ]] || die "${function_name} function was not defined"
}

docker_extra_args()
{
	local args=""

	# Required to mount inside a container
	args+=" --cap-add SYS_ADMIN"
	# Requred to chroot
	args+=" --cap-add SYS_CHROOT"
	# debootstrap needs to create device nodes to properly function
	args+=" --cap-add MKNOD"

	case "$1" in
	gentoo)
		# Required to build glibc
		args+=" --cap-add SYS_PTRACE"
		# mount portage volume
		# shellcheck disable=SC2154
		args+=" -v ${gentoo_local_portage_dir}:/usr/portage/packages"
		# shellcheck disable=SC2154
		args+=" --volumes-from ${gentoo_portage_container}"
		;;
	debian | ubuntu | suse | devkit)
		source /etc/os-release

		case "${ID}" in
		fedora | centos | rhel)
			# Depending on the podman version, we'll face issues when passing
		        # `--security-opt apparmor=unconfined` on a system where not apparmor is not installed.
			# Because of this, let's just avoid adding this option when the host OS comes from Red Hat.

			# A explict check for podman, at least for now, can be avoided.
			;;
		*)
			# When AppArmor is enabled, mounting inside a container is blocked with docker-default profile.
			# See https://github.com/moby/moby/issues/16429
			args+=" --security-opt apparmor=unconfined"
			;;
		esac
		;;
	*)
		;;
	esac

	echo "${args}"
}

setup_agent_init()
{
	agent_bin="$1"
	init_bin="$2"

	[[ -z "${agent_bin}" ]] && die "need agent binary path"
	[[ -z "${init_bin}" ]] && die "need init bin path"

	info "Install ${agent_bin} as init process"
	mv -f "${agent_bin}" "${init_bin}"
	OK "Agent is installed as init process"
}

copy_kernel_modules()
{
	local module_dir="$1"
	local rootfs_dir="$2"

	[[ -z "${module_dir}" ]] && die "need module directory"
	[[ -z "${rootfs_dir}" ]] && die "need rootfs directory"

	local dest_dir="${rootfs_dir}/lib/modules"

	info "Copy kernel modules from ${KERNEL_MODULES_DIR}"
	mkdir -p "${dest_dir}"
	cp -a "${KERNEL_MODULES_DIR}" "${dest_dir}/"
	OK "Kernel modules copied"
}

error_handler()
{
	[[ "$?" -eq 0 ]] && return

	if [[ -n "${GRACEFUL_EXIT}" ]] && [[ -n "${BUILD_CAN_FAIL}" ]]; then
		info "Detected a build error, but ${distro} is allowed to fail (BUILD_CAN_FAIL specified), so exiting sucessfully"
		touch "$(dirname "${ROOTFS_DIR}")/${distro}_fail"
		exit 0
	fi
}

# Compares two SEMVER-style versions passed as arguments, up to the MINOR version
# number.
# Returns a zero exit code if the version specified by the first argument is
# older OR equal than / to the version in the second argument, non-zero exit
# code otherwise.
compare_versions()
{
	local v1_str v2_str
	v1_str=$(echo "$1" | awk 'BEGIN {FS = "."} {print $1" "$2}')
	v2_str=$(echo "$2" | awk 'BEGIN {FS = "."} {print $1" "$2}')
	typeset -i -a v1
	read -ra v1 <<< "${v1_str}"
	typeset -i -a v2
	read -ra v2 <<< "${v2_str}"

	# Sanity check: first version can't be all zero
	[[ "${v1[0]}" -eq "0" ]] && \
		[[ "${v1[1]}" -eq "0" ]] && \
		die "Failed to parse version number"

	# Major
	[[ "${v1[0]}" -gt "${v2[0]}" ]] && { false; return; }

	# Minor
	[[ "${v1[0]}" -eq "${v2[0]}" ]] && \
		[[ "${v1[1]}" -gt "${v2[1]}" ]] && { false; return; }

	true
}

check_env_variables()
{
	[[ "${AGENT_INIT}" == "yes" ]] || [[ "${AGENT_INIT}" == "no" ]] || die "AGENT_INIT(${AGENT_INIT}) is invalid (must be yes or no)"
	[[ "${AGENT_POLICY}" == "yes" ]] || [[ "${AGENT_POLICY}" == "no" ]] || die "AGENT_POLICY(${AGENT_POLICY}) is invalid (must be yes or no)"

	[[ -n "${KERNEL_MODULES_DIR}" ]] && [[ ! -d "${KERNEL_MODULES_DIR}" ]] && die "KERNEL_MODULES_DIR defined but is not an existing directory"

	if [[ "${AGENT_POLICY}" == "yes" ]]; then
		[[ ! -f "${agent_policy_file}" ]] && die "agent policy file not found in '${agent_policy_file}'"
	fi

	[[ "${YAKUZA_VERDICT}" == "yes" ]] || [[ "${YAKUZA_VERDICT}" == "no" ]] || die "YAKUZA_VERDICT(${YAKUZA_VERDICT}) is invalid (must be yes or no)"

	if [[ "${YAKUZA_VERDICT}" == "yes" ]]; then
		[[ "${ARCH}" == "x86_64" ]] || die "YAKUZA_VERDICT needs ARCH=x86_64, not ${ARCH}"
		[[ -f "${YAKUZA_VERDICTD}" ]] || die "YAKUZA_VERDICT needs YAKUZA_VERDICTD, the path to a built verdict server"
	fi

	[[ "${YAKUZA_ADMISSION}" == "yes" ]] || [[ "${YAKUZA_ADMISSION}" == "no" ]] || die "YAKUZA_ADMISSION(${YAKUZA_ADMISSION}) is invalid (must be yes or no)"

	if [[ "${YAKUZA_ADMISSION}" == "yes" ]]; then
		[[ "${YAKUZA_VERDICT}" == "yes" ]] || die "YAKUZA_ADMISSION needs YAKUZA_VERDICT=yes"
		[[ -f "${YAKUZA_OWNER}" ]] || die "YAKUZA_ADMISSION needs YAKUZA_OWNER, the path to the owner file"
		# The agent takes one line and at most one newline after it, so the image gets no other.
		local owner_text
		# The "x" keeps the newlines that a command substitution would drop.
		owner_text="$(cat "${YAKUZA_OWNER}" && echo x)" || die "could not read ${YAKUZA_OWNER}"
		[[ "${owner_text%x}" =~ ^[0-9a-f]{64}\ [0-9a-f]{64}$'\n'?$ ]] ||
			die "${YAKUZA_OWNER} is not one line of an authority and a public key"
	fi

	[[ -n "${OSBUILDER_VERSION}" ]] || die "need osbuilder version"
}

build_nvidia_gpu_extension_in_container()
{
	local container_engine
	local image_name="nvidia-gpu-extension-osbuilder"
	local nvidia_dir="${script_dir}/nvidia"
	local cuda_repo_url cuda_repo_pkg gpu_base_os_version ctk_version
	local tools_repo_url tools_repo_pkg upx_version
	local driver_repo_url driver_repo_pkg
	local dcgm_version dcgm_exporter_version
	local -a build_args run_args

	if [[ -n "${USE_DOCKER}" ]]; then
		container_engine="docker"
	elif [[ -n "${USE_PODMAN}" ]]; then
		container_engine="podman"
	else
		die "nvidia-gpu-extension requires USE_DOCKER or USE_PODMAN"
	fi

	cuda_repo_url=$(get_package_version_from_kata_yaml "externals.nvidia.cuda.repo.${ARCH}.url")
	cuda_repo_pkg=$(get_package_version_from_kata_yaml "externals.nvidia.cuda.repo.${ARCH}.pkg")
	gpu_base_os_version=$(get_package_version_from_kata_yaml "assets.image.architecture.${ARCH}.nvidia-gpu.version")
	tools_repo_url=$(get_package_version_from_kata_yaml "externals.nvidia.tools.repo.${ARCH}.url")
	tools_repo_pkg=$(get_package_version_from_kata_yaml "externals.nvidia.tools.repo.${ARCH}.pkg")
	driver_repo_url=$(get_package_version_from_kata_yaml "externals.nvidia.driver.repo.${ARCH}.url")
	driver_repo_pkg=$(get_package_version_from_kata_yaml "externals.nvidia.driver.repo.${ARCH}.pkg")
	# Both or neither - fail before anything builds, not an hour later
	# inside the chroot.
	if [[ -n "${driver_repo_url}${driver_repo_pkg}" ]] && { [[ -z "${driver_repo_url}" ]] || [[ -z "${driver_repo_pkg}" ]]; }; then
		die "driver repository misconfigured: url='${driver_repo_url}' pkg='${driver_repo_pkg}' - set both or neither"
	fi
	ctk_version=$(get_package_version_from_kata_yaml "externals.nvidia.ctk.version")
	upx_version=$(get_package_version_from_kata_yaml "externals.upx.version")
	dcgm_version=$(get_package_version_from_kata_yaml "externals.nvidia.dcgm.version")
	dcgm_exporter_version=$(get_package_version_from_kata_yaml "externals.nvidia.dcgm.exporter.version")

	[[ -n "${IMAGE_REGISTRY}" ]] \
		&& build_args+=(--build-arg "IMAGE_REGISTRY=${IMAGE_REGISTRY}")
	[[ "${container_engine}" == "podman" ]] \
		&& build_args+=(--runtime "${DOCKER_RUNTIME}")
	case "${ARCH}" in
		x86_64)  build_args+=(--platform linux/amd64) ;;
		aarch64) build_args+=(--platform linux/arm64) ;;
	esac

	generate_dockerfile "${nvidia_dir}"
	"${container_engine}" build \
		"${build_args[@]}" \
		--build-arg "http_proxy=${http_proxy}" \
		--build-arg "https_proxy=${https_proxy}" \
		--build-arg "ARCH=${ARCH}" \
		--build-arg "NVIDIA_GPU_STACK=${NVIDIA_GPU_STACK}" \
		--build-arg "CUDA_REPO_OS_VERSION=${gpu_base_os_version}" \
		--build-arg "CUDA_REPO_URL=${cuda_repo_url}" \
		--build-arg "CUDA_REPO_PKG=${cuda_repo_pkg}" \
		--build-arg "TOOLS_REPO_URL=${tools_repo_url}" \
		--build-arg "TOOLS_REPO_PKG=${tools_repo_pkg}" \
		--build-arg "DRIVER_REPO_URL=${driver_repo_url}" \
		--build-arg "DRIVER_REPO_PKG=${driver_repo_pkg}" \
		--build-arg "CTK_VERSION=${ctk_version}" \
		--build-arg "DCGM_VERSION=${dcgm_version}" \
		--build-arg "DCGM_EXPORTER_VERSION=${dcgm_exporter_version}" \
		--build-arg "UPX_VERSION=${upx_version}" \
		-t "${image_name}" "${nvidia_dir}"

	run_args=(
		--rm
		--runtime "${DOCKER_RUNTIME}"
		--env "ARCH=${ARCH}"
		--env "BUILD_VARIANT=${BUILD_VARIANT}"
		--env "DEBUG=${DEBUG}"
		--env "NVIDIA_GPU_STACK=${NVIDIA_GPU_STACK}"
		--env "NVIDIA_GPU_EXTENSION_CONTAINER=yes"
		--env "ROOTFS_DIR=/rootfs"
		--volume "${repo_dir}:/kata-containers"
		--volume "${ROOTFS_DIR}:/rootfs"
	)

	"${container_engine}" run "${run_args[@]}" "${image_name}" \
		bash /kata-containers/tools/osbuilder/rootfs-builder/rootfs.sh
}

# Builds a rootfs based on the distro name provided as argument
build_rootfs_distro()
{
	repo_dir="${script_dir}/../../../"
	[[ -n "${distro}" ]] || usage 1
	distro_config_dir="${script_dir}/${distro}"

	[[ -d "${distro_config_dir}" ]] || die "Not found configuration directory ${distro_config_dir}"

	# Source config.sh from distro
	rootfs_config="${distro_config_dir}/${CONFIG_SH}"
	# shellcheck source=/dev/null
	source "${rootfs_config}"

	if [[ -z "${ROOTFS_DIR}" ]]; then
		 # shellcheck disable=SC2154
		 ROOTFS_DIR="${script_dir}/rootfs-${OS_NAME}"
	fi

	if [[ -e "${distro_config_dir}/${LIB_SH}" ]];then
		rootfs_lib="${distro_config_dir}/${LIB_SH}"
		info "rootfs_lib.sh file found. Loading content"
		# shellcheck source=/dev/null
		source "${rootfs_lib}"
	fi

	# shellcheck disable=SC2034
	CONFIG_DIR=${distro_config_dir}
	check_function_exist "build_rootfs"

	if [[ -z "${INSIDE_CONTAINER}" ]] ; then
		# Capture errors, but only outside of the docker container
		trap error_handler ERR
	fi

	if [[ -d "${ROOTFS_DIR}" ]] && [[ "${ROOTFS_DIR}" != "/" ]]; then
		rm -rf "${ROOTFS_DIR:?}"/*
	else
		mkdir -p "${ROOTFS_DIR}"
	fi

	if [[ "${SELINUX}" == "yes" ]]; then
		if [[ "${AGENT_INIT}" == "yes" ]]; then
			die "Guest SELinux with the agent init is not supported yet"
		fi
		if [[ "${distro}" != "centos" ]]; then
			die "The guest rootfs must be CentOS to enable guest SELinux"
		fi
	fi

	if [[ "${BUILD_VARIANT}" == "nvidia-gpu-extension" ]]; then
		build_nvidia_gpu_extension_in_container
		exit $?
	fi

	if [[ -z "${USE_DOCKER}" ]] && [[ -z "${USE_PODMAN}" ]]; then
		info "build directly"
		build_rootfs "${ROOTFS_DIR}"
	else
		engine_build_args=""
		if [[ -n "${USE_DOCKER}" ]]; then
			container_engine="docker"
		elif [[ -n "${USE_PODMAN}" ]]; then
			container_engine="podman"
			engine_build_args+=" --runtime ${DOCKER_RUNTIME}"
		fi

		image_name="${distro}-rootfs-osbuilder"

		if [[ -n "${IMAGE_REGISTRY}" ]]; then
			engine_build_args+=" --build-arg IMAGE_REGISTRY=${IMAGE_REGISTRY}"
		fi

		# setup to install rust here
		generate_dockerfile "${distro_config_dir}"
		# shellcheck disable=SC2086
		"${container_engine}" build  \
			${engine_build_args} \
			--build-arg http_proxy="${http_proxy}" \
			--build-arg https_proxy="${https_proxy}" \
			--build-arg RUST_TOOLCHAIN="$(get_package_version_from_kata_yaml  "languages.rust.meta.newest-version")" \
			--build-arg GO_VERSION="$(get_package_version_from_kata_yaml  "languages.golang.version")" \
			-t "${image_name}" "${distro_config_dir}"

		# fake mapping if KERNEL_MODULES_DIR is unset
		kernel_mod_dir=${KERNEL_MODULES_DIR:-${ROOTFS_DIR}}

		engine_run_args=""
		engine_run_args+=" --rm"
		# apt sync scans all possible fds in order to close them, incredibly slow on VMs
		engine_run_args+=" --ulimit nofile=262144:262144"
		engine_run_args+=" --runtime ${DOCKER_RUNTIME}"

		if [[ -n "${AGENT_SOURCE_BIN}" ]] && [[ -n "${AGENT_TARBALL}" ]]; then
			die "AGENT_SOURCE_BIN and AGENT_TARBALL should never be used together!"
		fi

		if [[ -n "${AGENT_SOURCE_BIN}" ]] ; then
			engine_run_args+=" --env AGENT_SOURCE_BIN=${AGENT_SOURCE_BIN}"
			engine_run_args+=" -v ${AGENT_SOURCE_BIN}:${AGENT_SOURCE_BIN}"
		fi

		if [[ -n "${AGENT_TARBALL}" ]] ; then
			engine_run_args+=" --env AGENT_TARBALL=${AGENT_TARBALL}"
			engine_run_args+=" -v $(dirname "${AGENT_TARBALL}"):$(dirname "${AGENT_TARBALL}")"
		fi

		if [[ -n "${COCO_GUEST_COMPONENTS_TARBALL}" ]] ; then
			CONFIDENTIAL_GUEST="yes"
			engine_run_args+=" --env COCO_GUEST_COMPONENTS_TARBALL=${COCO_GUEST_COMPONENTS_TARBALL}"
			engine_run_args+=" -v $(dirname "${COCO_GUEST_COMPONENTS_TARBALL}"):$(dirname "${COCO_GUEST_COMPONENTS_TARBALL}")"
		fi

		if [[ -n "${PAUSE_IMAGE_TARBALL}" ]]; then
			engine_run_args+=" --env PAUSE_IMAGE_TARBALL=${PAUSE_IMAGE_TARBALL}"
			engine_run_args+=" -v $(dirname "${PAUSE_IMAGE_TARBALL}"):$(dirname "${PAUSE_IMAGE_TARBALL}")"
		fi

		if [[ -n "${GUEST_HOOKS_TARBALL}" ]]; then
			engine_run_args+=" --env GUEST_HOOKS_TARBALL=${GUEST_HOOKS_TARBALL}"
			engine_run_args+=" -v $(dirname "${GUEST_HOOKS_TARBALL}"):$(dirname "${GUEST_HOOKS_TARBALL}")"
		fi

		if [[ "${YAKUZA_VERDICT}" == "yes" ]]; then
			local verdictd
			verdictd="$(readlink -f -v "${YAKUZA_VERDICTD}")"
			engine_run_args+=" --env YAKUZA_VERDICTD=${verdictd}"
			engine_run_args+=" -v ${verdictd}:${verdictd}:ro"
		fi

		if [[ "${YAKUZA_ADMISSION}" == "yes" ]]; then
			local owner
			owner="$(readlink -f -v "${YAKUZA_OWNER}")"
			engine_run_args+=" --env YAKUZA_OWNER=${owner}"
			engine_run_args+=" -v ${owner}:${owner}:ro"
		fi

		# Install yq to /usr/local/bin inside the container instead of relying on
		# a host GOPATH bind-mount (ci/install_yq.sh).
		engine_run_args+=" --env INSTALL_IN_GOPATH=false"

		engine_run_args+=" $(docker_extra_args "${distro}")"

		# Relabel volumes so SELinux allows access (see docker-run(1))
		if command -v selinuxenabled > /dev/null && selinuxenabled ; then
			for volume_dir in "${script_dir}" \
					  "${ROOTFS_DIR}" \
					  "${script_dir}/../scripts" \
					  "${kernel_mod_dir}"; do
				chcon -Rt svirt_sandbox_file_t "${volume_dir}"
			done
		fi

		before_starting_container
		trap after_stopping_container EXIT

		#Make sure we use a compatible runtime to build rootfs
		# In case Clear Containers Runtime is installed we dont want to hit issue:
		#https://github.com/clearcontainers/runtime/issues/828
		# shellcheck disable=SC2086,SC2154
		"${container_engine}" run  \
			--env https_proxy="${https_proxy}" \
			--env http_proxy="${http_proxy}" \
			--env AGENT_VERSION="${AGENT_VERSION}" \
			--env ROOTFS_DIR="/rootfs" \
			--env AGENT_BIN="${AGENT_BIN}" \
			--env AGENT_INIT="${AGENT_INIT}" \
			--env AGENT_POLICY_FILE="${AGENT_POLICY_FILE}" \
			--env ARCH="${ARCH}" \
			--env MEASURED_ROOTFS="${MEASURED_ROOTFS}" \
			--env KERNEL_MODULES_DIR="${KERNEL_MODULES_DIR}" \
			--env LIBC="${LIBC}" \
			--env EXTRA_PKGS="${EXTRA_PKGS}" \
			--env REPO_URL="${REPO_URL}" \
			--env REPO_URL_X86_64="${REPO_URL_X86_64}" \
			--env REPO_COMPONENTS="${REPO_COMPONENTS}" \
			--env OSBUILDER_VERSION="${OSBUILDER_VERSION}" \
			--env OS_VERSION="${OS_VERSION}" \
			--env BUILD_VARIANT="${BUILD_VARIANT}" \
			--env ROOTFS_ONLY="${ROOTFS_ONLY}" \
			--env INSIDE_CONTAINER=1 \
			--env SECCOMP="${SECCOMP}" \
			--env SELINUX="${SELINUX}" \
			--env DEBUG="${DEBUG}" \
			--env HOME="/root" \
			--env AGENT_POLICY="${AGENT_POLICY}" \
			--env YAKUZA_VERDICT="${YAKUZA_VERDICT}" \
			--env YAKUZA_ADMISSION="${YAKUZA_ADMISSION}" \
			--env CONFIDENTIAL_GUEST="${CONFIDENTIAL_GUEST}" \
			--env NVIDIA_GPU_STACK="${NVIDIA_GPU_STACK}" \
			--env KBUILD_SIGN_PIN="${KBUILD_SIGN_PIN}" \
			-v "${repo_dir}":"/kata-containers" \
			-v "${ROOTFS_DIR}":"/rootfs" \
			-v "${script_dir}/../scripts":"/scripts" \
			-v "${kernel_mod_dir}":"${kernel_mod_dir}" \
			${engine_run_args} \
			${image_name} \
			bash /kata-containers/tools/osbuilder/rootfs-builder/rootfs.sh "${distro}"

		exit $?
	fi
}

# Used to create a minimal directory tree where the agent can be installed.
# This is used when a distro is not specified.
prepare_overlay()
{
	pushd "${ROOTFS_DIR}" > /dev/null
	mkdir -p ./etc ./lib/systemd ./sbin ./var

	# This symlink hacking is mostly to make later rootfs
	# validation work correctly for the dracut case.
	# We skip this if /sbin/init exists in the rootfs, meaning
	# we were passed a pre-populated rootfs directory
	if [[ ! -e ./sbin/init ]]; then
		ln -sf  ./usr/lib/systemd/systemd ./init
		ln -sf  /init ./sbin/init
	fi

	popd  > /dev/null
}

# Setup an existing rootfs directory, based on the OPTIONAL distro name
# provided as argument
setup_rootfs()
{
	info "Create symlink to /tmp in /var to create private temporal directories with systemd"
	pushd "${ROOTFS_DIR}" >> /dev/null
	if [[ "${PWD}" != "/" ]] ; then
		rm -rf ./var/cache/ ./var/lib ./var/log ./var/tmp
	fi

	ln -s ../tmp ./var/

	# For some distros tmp.mount may not be installed by default in systemd paths
	if ! [[ -f "./etc/systemd/system/tmp.mount" ]] && \
		! [[ -f "./usr/lib/systemd/system/tmp.mount" ]] &&
		[[ "${AGENT_INIT}" != "yes" ]]; then
		local unitFile="./etc/systemd/system/tmp.mount"
		info "Install tmp.mount in ./etc/systemd/system"
		mkdir -p "$(dirname "${unitFile}")"
		cp ./usr/share/systemd/tmp.mount "${unitFile}" || cat > "${unitFile}" << EOF
#  This file is part of systemd.
#
#  systemd is free software; you can redistribute it and/or modify it
#  under the terms of the GNU Lesser General Public License as published by
#  the Free Software Foundation; either version 2.1 of the License, or
#  (at your option) any later version.

[Unit]
Description=Temporary Directory (/tmp)
Documentation=man:hier(7)
Documentation=https://www.freedesktop.org/wiki/Software/systemd/APIFileSystems
ConditionPathIsSymbolicLink=!/tmp
DefaultDependencies=no
Conflicts=umount.target
Before=local-fs.target umount.target
After=swap.target

[Mount]
What=tmpfs
Where=/tmp
Type=tmpfs
Options=mode=1777,strictatime,nosuid,nodev
EOF
	fi

	popd  >> /dev/null

	[[ -n "${KERNEL_MODULES_DIR}" ]] && copy_kernel_modules "${KERNEL_MODULES_DIR}" "${ROOTFS_DIR}"

	info "Create ${ROOTFS_DIR}/etc"
	mkdir -p "${ROOTFS_DIR}/etc"

	case "${distro}" in
		"ubuntu" | "debian")
			echo "I am ubuntu or debian"
			chrony_conf_file="${ROOTFS_DIR}/etc/chrony/chrony.conf"
			chrony_systemd_service="${ROOTFS_DIR}/lib/systemd/system/chrony.service"
			;;
		*)
			chrony_conf_file="${ROOTFS_DIR}/etc/chrony.conf"
			chrony_systemd_service="${ROOTFS_DIR}/usr/lib/systemd/system/chronyd.service"
			;;
	esac

	info "Configure chrony file ${chrony_conf_file}"
	cat >> "${chrony_conf_file}" <<EOF
refclock PHC /dev/ptp0 poll 3 dpoll -2 offset 0
# Step the system clock instead of slewing it if the adjustment is larger than
# one second, at any time
makestep 1 -1
EOF

	# Comment out ntp sources for chrony to be extra careful
	# Reference:  https://chrony.tuxfamily.org/doc/3.4/chrony.conf.html
	sed -i 's/^\(server \|pool \|peer \)/# &/g'  "${chrony_conf_file}"

	if [[ -f "${chrony_systemd_service}" ]]; then
		# Remove user option, user could not exist in the rootfs
		# Set the /var/lib/chrony for ReadWritePaths to be ignored if
		# its nonexistent, this broke the service on boot previously
		# due to the directory not being present "(code=exited, status=226/NAMESPACE)"
		sed -i -e 's/^\(ExecStart=.*\)-u [[:alnum:]]*/\1/g' \
		       -e '/^\[Unit\]/a ConditionPathExists=\/dev\/ptp0' \
		       -e 's/^ReadWritePaths=\(.\+\) \/var\/lib\/chrony \(.\+\)$/ReadWritePaths=\1 -\/var\/lib\/chrony \2/m' \
		       "${chrony_systemd_service}"
		# Disable automatic directory creation
		sed -i -e 's/^\(StateDirectory=\)/#\1/g' \
		       -e 's/^\(LogsDirectory=\)/#\1/g' \
		       "${chrony_systemd_service}"
	fi

	AGENT_DIR="${ROOTFS_DIR}/usr/bin"
	AGENT_DEST="${AGENT_DIR}/${AGENT_BIN}"

	if [[ -z "${AGENT_SOURCE_BIN}" ]] && [[ -z "${AGENT_TARBALL}" ]] ; then
		# shellcheck disable=SC1091
		test -r "${HOME}/.cargo/env" && source "${HOME}/.cargo/env"
		# rust agent needs ${ARCH}-unknown-linux-${LIBC}
		if ! (rustup show | grep -v linux-"${LIBC}" > /dev/null); then
			if [[ "${RUST_VERSION}" == "null" ]]; then
				detect_rust_version || \
					die "Could not detect the required rust version for AGENT_VERSION='${AGENT_VERSION:-main}'."
			fi
			bash "${script_dir}"/../../../tests/install_rust.sh "${RUST_VERSION}"
		fi
		# shellcheck disable=SC1091
		test -r "${HOME}/.cargo/env" && source "${HOME}/.cargo/env"

		agent_dir="${script_dir}/../../../src/agent/"

		if [[ "${SECCOMP}" == "yes" ]]; then
			info "Set up libseccomp"
			detect_libseccomp_info || \
				die "Could not detect the required libseccomp version and url"
			libseccomp_install_dir=$(mktemp -d -t libseccomp.XXXXXXXXXX)
			export libseccomp_install_dir
			gperf_install_dir=$(mktemp -d -t gperf.XXXXXXXXXX)
			export gperf_install_dir
			"${script_dir}"/../../../ci/install_libseccomp.sh "${libseccomp_install_dir}" "${gperf_install_dir}"
			echo "Set environment variables for the libseccomp crate to link the libseccomp library statically"
			export LIBSECCOMP_LINK_TYPE=static
			export LIBSECCOMP_LIB_PATH="${libseccomp_install_dir}/lib"
		fi

		info "Build agent"
		pushd "${agent_dir}"
		if [[ -n "${AGENT_VERSION}" ]]; then
			if git checkout "${AGENT_VERSION}"; then
				OK "git checkout successful"
			else
				die "checkout agent ${AGENT_VERSION} failed!"
			fi
		fi
		make clean
		make LIBC="${LIBC}" INIT="${AGENT_INIT}" SECCOMP="${SECCOMP}" AGENT_POLICY="${AGENT_POLICY}" YAKUZA_VERDICT="${YAKUZA_VERDICT}" YAKUZA_ADMISSION="${YAKUZA_ADMISSION}"
		make install DESTDIR="${ROOTFS_DIR}" LIBC="${LIBC}" INIT="${AGENT_INIT}" YAKUZA_VERDICT="${YAKUZA_VERDICT}" YAKUZA_ADMISSION="${YAKUZA_ADMISSION}"
		if [[ "${SECCOMP}" == "yes" ]]; then
			rm -rf "${libseccomp_install_dir}" "${gperf_install_dir}"
		fi
		popd
	elif [[ -n "${AGENT_SOURCE_BIN}" ]]; then
		mkdir -p "${AGENT_DIR}"
		cp "${AGENT_SOURCE_BIN}" "${AGENT_DEST}"
		OK "cp ${AGENT_SOURCE_BIN} ${AGENT_DEST}"
	else
		tar  --zstd -xvf "${AGENT_TARBALL}" -C "${ROOTFS_DIR}"
	fi

	${stripping_tool} "${ROOTFS_DIR}"/usr/bin/kata-agent

	[[ -x "${AGENT_DEST}" ]] || die "${AGENT_DEST} is not installed in ${ROOTFS_DIR}"
	OK "Agent installed"

	if [[ "${YAKUZA_VERDICT}" == "yes" ]]; then
		info "Install the Yakuza verdict server and its method list"
		# A tarball or a binary built without the gate would ask the server nothing.
		grep -q "/usr/bin/yakuza-verdictd" "${AGENT_DEST}" || \
			die "${AGENT_DEST} was not built with YAKUZA_VERDICT=yes"
		install -D -o root -g root -m 0755 "${YAKUZA_VERDICTD}" -T "${ROOTFS_DIR}/usr/bin/yakuza-verdictd"
		install -D -o root -g root -m 0644 "${script_dir}/../../../src/yakuza/policy/methods" \
			-T "${ROOTFS_DIR}/etc/yakuza/policy"
	fi

	if [[ "${YAKUZA_ADMISSION}" == "yes" ]]; then
		info "Install the owner that deploy admission answers to"
		grep -q "/etc/yakuza/admission/owner" "${AGENT_DEST}" || \
			die "${AGENT_DEST} was not built with YAKUZA_ADMISSION=yes"
		install -D -o root -g root -m 0444 "${YAKUZA_OWNER}" -T "${ROOTFS_DIR}/etc/yakuza/admission/owner"
	fi

	if [[ "${AGENT_INIT}" == "yes" ]]; then
		setup_agent_init "${AGENT_DEST}" "${init}"
	else
		info "Setup systemd-base environment for kata-agent"
		# Setup systemd-based environment for kata-agent
		mkdir -p "${ROOTFS_DIR}/etc/systemd/system/basic.target.wants"
		ln -sf "/usr/lib/systemd/system/kata-containers.target" "${ROOTFS_DIR}/etc/systemd/system/basic.target.wants/kata-containers.target"
		mkdir -p "${ROOTFS_DIR}/etc/systemd/system/kata-containers.target.wants"
		ln -sf "/usr/lib/systemd/system/dbus.socket" "${ROOTFS_DIR}/etc/systemd/system/kata-containers.target.wants/dbus.socket"
		chmod g+rx,o+x "${ROOTFS_DIR}"

		if [[ "${CONFIDENTIAL_GUEST}" == "yes" ]]; then
			info "Tweaking /run to use 50% of the available memory"
			# Tweak the kata-agent service to have /run using 50% of the memory available
			# This is needed as, by default, systemd would only allow 10%, which is way
			# too low, even for very small test images
			fstab_file="${ROOTFS_DIR}/etc/fstab"
			[[ -e "${fstab_file}" ]] && sed -i '/\/run/d' "${fstab_file}"
			echo "tmpfs /run tmpfs nodev,nosuid,size=50% 0 0" >> "${fstab_file}"

			kata_systemd_target="${ROOTFS_DIR}/usr/lib/systemd/system/kata-containers.target"
			grep -qE "^Requires=.*systemd-remount-fs.service.*" "${kata_systemd_target}" || \
				echo "Requires=systemd-remount-fs.service" >> "${kata_systemd_target}"
		fi
	fi

	if [[ "${AGENT_POLICY}" == "yes" ]]; then
		info "Install the default policy"
		# Install default settings for the kata-opa service.
		local opa_settings_dir="/etc/kata-opa"
		local policy_file_name
		policy_file_name="$(basename "${agent_policy_file}")"
		local policy_dir="${ROOTFS_DIR}/${opa_settings_dir}"
		mkdir -p "${policy_dir}"
		install -D -o root -g root -m 0644 "${agent_policy_file}" -T "${policy_dir}/${policy_file_name}"
		ln -sf "${policy_file_name}" "${policy_dir}/default-policy.rego"
	fi

	if [[ -n "${GUEST_HOOKS_TARBALL}" ]]; then
		info "Install the ${GUEST_HOOKS_TARBALL} guest hooks"
		tar --zstd -xvf "${GUEST_HOOKS_TARBALL}" -C "${ROOTFS_DIR}"
	fi

	info "Check init is installed"
	[[ -x "${init}" ]] || [[ -L "${init}" ]] || die "/sbin/init is not installed in ${ROOTFS_DIR}"
	OK "init is installed"

	if [[ -n "${PAUSE_IMAGE_TARBALL}" ]] ; then
		info "Installing the pause image tarball"
		tar --zstd -xvf "${PAUSE_IMAGE_TARBALL}" -C "${ROOTFS_DIR}"
	fi

	if [[ -n "${COCO_GUEST_COMPONENTS_TARBALL}" ]] ; then
		info "Installing the Confidential Containers guest components tarball"
		tar --zstd -xvf "${COCO_GUEST_COMPONENTS_TARBALL}" -C "${ROOTFS_DIR}"
	fi

	# Create an empty /etc/resolv.conf, to allow agent to bind mount container resolv.conf to Kata VM
	# An empty ROOTFS_DIR here would make the lines below unlink and recreate
	# the build machine's own resolver, so refuse to run rather than guess.
	dns_file="${ROOTFS_DIR:?}/etc/resolv.conf"
	if [[ -L "${dns_file}" ]]; then
		# if /etc/resolv.conf is a link, it cannot be used for bind mount
		rm -f "${dns_file}"
	fi
	info "Create /etc/resolv.conf file in rootfs if not exist"
	touch "${dns_file}"

	if [[ "${should_delete_unnecessary_files}" == "yes" ]]; then
	    delete_unnecessary_files
	fi

	info "Creating summary file"
	create_summary_file "${ROOTFS_DIR}"
}

parse_arguments()
{
	[[ "$#" -eq 0 ]] && usage && return 0

	while getopts a:dhlo:r:t: opt
	do
		case ${opt} in
			a)	AGENT_VERSION="${OPTARG}" ;;
			d)	should_delete_unnecessary_files="yes" ;;
			h)	usage ;;
			l)	get_distros | sort && exit 0;;
			o)	OSBUILDER_VERSION="${OPTARG}" ;;
			r)	ROOTFS_DIR="${OPTARG}" ;;
			t)	get_test_config "${OPTARG}" && exit 0;;
			*)  die "Found an invalid option";;
		esac
	done

	shift $((OPTIND - 1))
	distro="$1"
}

detect_host_distro()
{
	source /etc/os-release

	case "${ID}" in
		"*suse*")
			distro="suse"
			;;
		*)
			distro="${ID}"
			;;
	esac
}

delete_unnecessary_files()
{
	info "Removing unneeded systemd services and sockets"
	for u in "${systemd_units[@]}"; do
		find "${ROOTFS_DIR}" \
			\( -type f -o -type l \) \
			\( -name "${u}.service" -o -name "${u}.socket" \) \
			-exec echo "deleting {}" \; \
			-exec rm -f {} \;
	done

	info "Removing unneeded systemd files"
	for u in "${systemd_files[@]}"; do
		find "${ROOTFS_DIR}" \
			\( -type f -o -type l \) \
			-name "${u}" \
			-exec echo "deleting {}" \; \
			-exec rm -f {} \;
	done
}

main()
{
	# The dedicated GPU-extension image already contains the pinned NVIDIA
	# packages. It needs no distro bootstrap or generic agent/rootfs setup.
	if [[ "${NVIDIA_GPU_EXTENSION_CONTAINER:-no}" == "yes" ]]; then
		[[ "${BUILD_VARIANT}" == "nvidia-gpu-extension" ]] \
			|| die "NVIDIA_GPU_EXTENSION_CONTAINER requires nvidia-gpu-extension"
		[[ -d "${ROOTFS_DIR}" ]] \
			|| die "Invalid rootfs directory: '${ROOTFS_DIR}'"
		setup_nvidia_gpu_extension_rootfs
		return $?
	fi

	parse_arguments "$@"
	check_env_variables

	if [[ -n "${distro}" ]]; then
		build_rootfs_distro
	else
		#Make sure ROOTFS_DIR is set correctly
		[[ -d "${ROOTFS_DIR}" ]] || die "Invalid rootfs directory: '${ROOTFS_DIR}'"

		# Set the distro for dracut build method
		detect_host_distro
		prepare_overlay
	fi

	# Extension assembly is only valid inside its dedicated package-baked image.
	if [[ "${BUILD_VARIANT}" == "nvidia-gpu-extension" ]]; then
		die "nvidia-gpu-extension must be built with USE_DOCKER or USE_PODMAN"
	fi

	# Guest extension rootfses (e.g. the devkit debug extension) ship no
	# kata-agent, so stop after the distro rootfs is built and skip the
	# agent/systemd setup below.
	if [[ "${ROOTFS_ONLY}" == "yes" ]]; then
		info "ROOTFS_ONLY set: skipping agent and systemd setup"
		return 0
	fi

	init="${ROOTFS_DIR}/sbin/init"
	setup_rootfs

	if is_nvidia_variant; then
		# The monolith and nvidia base continue to share stage-one.
		setup_nvidia_gpu_rootfs_stage_one
		setup_nvidia_gpu_rootfs_stage_two
		return $?
	fi
}

main "$@"
