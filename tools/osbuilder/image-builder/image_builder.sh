#!/usr/bin/env bash
#
# Copyright (c) 2017-2019 Intel Corporation
# Copyright 2026 Google LLC
#
# SPDX-License-Identifier: Apache-2.0

[[ -z "${DEBUG}" ]] || set -x

set -o errexit
# set -o nounset
set -o pipefail

DOCKER_RUNTIME=${DOCKER_RUNTIME:-runc}
MEASURED_ROOTFS=${MEASURED_ROOTFS:-no}
IMAGE_SIZE_ALIGNMENT_MB=${IMAGE_SIZE_ALIGNMENT_MB:-128}

ARCH=${ARCH:-$(uname -m)}
BUILD_VARIANT=${BUILD_VARIANT:-}

readonly script_name="${0##*/}"
script_dir=$(dirname "$(readlink -f "$0")")
readonly script_dir
readonly lib_file="${script_dir}/../scripts/lib.sh"

readonly ext4_format="ext4"
readonly xfs_format="xfs"

# ext4: percentage of the filesystem which may only be allocated by privileged processes.
readonly reserved_blocks_percentage=3

# Where the rootfs starts in MB
readonly rootfs_start=1

# Where the rootfs ends in MB
readonly rootfs_end=-1

# DAX header size
# * NVDIMM driver reads the device namespace information from nvdimm namespace (4K offset).
#   The MBR #1 + DAX metadata are saved in the first 2MB of the image.
readonly dax_header_sz=2

# DAX aligment
# * DAX huge pages [2]: 2MB alignment
# [2] - https://nvdimm.wiki.kernel.org/2mib_fs_dax
readonly dax_alignment=2

# Set a default value
AGENT_INIT=${AGENT_INIT:-no}
SELINUX=${SELINUX:-no}
SELINUXFS="/sys/fs/selinux"

# shellcheck source=../scripts/lib.sh
# shellcheck disable=SC1091
source "${lib_file}"

usage() {
	cat <<EOF
Usage: ${script_name} [options] <rootfs-dir>
	This script will create a Kata Containers image file of
	an adequate size based on the <rootfs-dir> directory.

Options:
	-h Show this help
	-o Path to generate image file. ENV: IMAGE
	-r Free space of the root partition in MB. ENV: ROOT_FREE_SPACE
	-f Filesystem type to use, only ext4, xfs and erofs are supported. ENV: FS_TYPE

Extra environment variables:
	BUILD_VARIANT:  "substrate" builds a read-only ext4 image in userspace for
	                virtio-pmem, without the legacy NVDIMM metadata header.
	AGENT_BIN:      Use it to change the expected agent binary name
	AGENT_INIT:     Use kata agent as init process
	BLOCK_SIZE:     Use to specify the size of blocks in bytes. DEFAULT: 4096
	IMAGE_REGISTRY: Hostname for the image registry used to pull down the rootfs build image.
	NSDAX_BIN:      Use to specify path to pre-compiled 'nsdax' tool.
	SKIP_DAX_HEADER: If set to "yes", skip the DAX/NVDIMM header. Use for
	                virtio-blk-pci images that never use NVDIMM.
	                DEFAULT: "no"
	USE_DOCKER:     If set will build image in a Docker Container (requries docker)
	                DEFAULT: not set
	USE_PODMAN:     If set and USE_DOCKER not set, will build image in a Podman Container (requries podman)
	                DEFAULT: not set
	SELINUX:        If set to "yes", the rootfs is labeled for SELinux.
	                Make sure that selinuxfs is mounted to /sys/fs/selinux on the host
	                and the rootfs is built with SELINUX=yes.
	                DEFAULT value: "no"

Following diagram shows how the resulting image will look like

	.-----------.----------.---------------.-----------.
	| 0 - 512 B | 4 - 8 Kb |  2M - 2M+512B |    3M     |
	|-----------+----------+---------------+-----------+
	|   MBR #1  |   DAX    |    MBR #2     |  Rootfs   |
	'-----------'----------'---------------'-----------+
	      |          |      ^      |        ^
	      |          '-data-'      '--------'
	      |                                 |
	      '--------rootfs-partition---------'


MBR: Master boot record.
DAX: Metadata required by the NVDIMM driver to enable DAX in the guest [1][2] (struct nd_pfn_sb).
Rootfs: partition that contains the root filesystem (/usr, /bin, ect).

Kernels and hypervisors that support DAX/NVDIMM read the MBR #2, otherwise MBR #1 is read.

[1] - https://github.com/kata-containers/kata-containers/blob/main/tools/osbuilder/image-builder/nsdax.gpl.c
[2] - https://github.com/torvalds/linux/blob/master/drivers/nvdimm/pfn.h

EOF
}


# build the image using container engine
build_with_container() {
	local rootfs="$1"
	local image="$2"
	local fs_type="$3"
	local block_size="$4"
	local root_free_space="$5"
	local agent_bin="$6"
	local agent_init="$7"
	local container_engine="$8"
	local nsdax_bin="$9"
	local container_image_name="image-builder-osbuilder"
	local shared_files=""
	local selinuxfs=""

	image_dir=$(readlink -f "$(dirname "${image}")")
	image_name=$(basename "${image}")

	engine_build_args=""
	if [[ -n "${IMAGE_REGISTRY}" ]]; then
		engine_build_args+=" --build-arg IMAGE_REGISTRY=${IMAGE_REGISTRY}"
	fi
	if [[ -n "${USE_PODMAN}" ]]; then
		engine_build_args+=" --runtime ${DOCKER_RUNTIME}"
	fi

	# shellcheck disable=SC2154,SC2086,SC2248
	"${container_engine}" build \
		   ${engine_build_args} \
		   --build-arg http_proxy="${http_proxy}" \
		   --build-arg https_proxy="${https_proxy}" \
		   -t "${container_image_name}" "${script_dir}"

	readonly mke2fs_conf="/etc/mke2fs.conf"
	if [[ -f "${mke2fs_conf}" ]]; then
		shared_files+="-v ${mke2fs_conf}:${mke2fs_conf}:ro "
	fi

	if [[ "${SELINUX}" == "yes" ]]; then
		if mountpoint "${SELINUXFS}" > /dev/null; then
			selinuxfs="-v ${SELINUXFS}:${SELINUXFS}"
		else
			die "Make sure that SELinux is enabled on the host"
		fi
	fi

	# Check, with the tools of the container, that a measured erofs image
	# verifies against its root hash file, before building one.
	# The builder arguments are passed separately, so that the command text
	# holds no file names.
	local -a build_args=("/osbuilder/${script_name}" -o "/image/${image_name}" /rootfs)
	# shellcheck disable=SC2016
	local build_command='bash "$@"'
	if [[ "${MEASURED_ROOTFS}" == "yes" && "${fs_type}" == "erofs" ]]; then
		# shellcheck disable=SC2016
		build_command='bash /osbuilder/tests/measured_erofs.sh && bash "$@"'
	fi

	#Make sure we use a compatible runtime to build rootfs
	# In case Clear Containers Runtime is installed we dont want to hit issue:
	#https://github.com/clearcontainers/runtime/issues/828
	# shellcheck disable=SC2086,SC2154
	"${container_engine}" run  \
		   --rm \
		   --runtime "${DOCKER_RUNTIME}"  \
		   --privileged \
		   --env AGENT_BIN="${agent_bin}" \
		   --env AGENT_INIT="${agent_init}" \
		   --env FS_TYPE="${fs_type}" \
		   --env BLOCK_SIZE="${block_size}" \
		   --env ROOT_FREE_SPACE="${root_free_space}" \
		   --env NSDAX_BIN="${nsdax_bin}" \
		   --env SKIP_DAX_HEADER="${SKIP_DAX_HEADER}" \
		   --env MEASURED_ROOTFS="${MEASURED_ROOTFS}" \
		   --env SKIP_ROOTFS_CHECK="${SKIP_ROOTFS_CHECK:-no}" \
		   --env SELINUX="${SELINUX}" \
		   --env DEBUG="${DEBUG}" \
		   --env ARCH="${ARCH}" \
		   --env USER="$(id -u)" \
		   --env GROUP="$(id -g)" \
		   --env IMAGE_SIZE_ALIGNMENT_MB="${IMAGE_SIZE_ALIGNMENT_MB}" \
		   --env BUILD_VARIANT="${BUILD_VARIANT}" \
		   -v /dev:/dev \
		   -v "${script_dir}":"/osbuilder" \
		   -v "${script_dir}/../scripts":"/scripts" \
		   -v "${rootfs}":"/rootfs" \
		   -v "${image_dir}":"/image" \
		   ${selinuxfs} \
		   ${shared_files} \
		   "${container_image_name}" \
		   bash -c "${build_command}" bash "${build_args[@]}"
}

check_rootfs() {
	local rootfs="${1}"

	[[ -d "${rootfs}" ]] || die "${rootfs} is not a directory"

	# The kata rootfs image expect init and kata-agent to be installed
	init_path="/sbin/init"
	init="${rootfs}${init_path}"
	if [[ ! -x "${init}" ]] && [[ ! -L "${init}" ]]; then
		error "${init_path} is not installed in ${rootfs}"
		return 1
	fi
	OK "init is installed"


	candidate_systemd_paths="/usr/lib/systemd/systemd /lib/systemd/systemd"

	# check agent or systemd
	case "${AGENT_INIT}" in
		"no")
			# Check if we have alternative init systems installed
			# For now check if we have NVRC
			if grep -q "NVRC" < <(readlink "${rootfs}/sbin/init"); then
				OK "init is NVRC"
				return 0
			fi

			for systemd_path in ${candidate_systemd_paths}; do
				systemd="${rootfs}${systemd_path}"
				if [[ -x "${systemd}" ]] || [[ -L "${systemd}" ]]; then
					found="yes"
					break
				fi
			done
			if [[ ! "${found}" ]]; then
				error "None of ${candidate_systemd_paths} is installed in ${rootfs}"
				return 1
			fi
			OK "init is systemd"
			;;

		"yes")
			agent_path="/sbin/init"
			agent="${rootfs}${agent_path}"
			if  [[ ! -x "${agent}" ]]; then
				error "${agent_path} is not installed in ${rootfs}. Use AGENT_BIN env variable to change the expected agent binary name"
				return 1
			fi
			# checksum must be different to system
			for systemd_path in ${candidate_systemd_paths}; do
				systemd="${rootfs}${systemd_path}"
				if [[ -f "${systemd}" ]] && cmp -s "${systemd}" "${agent}"; then
					error "The agent is not the init process. ${agent_path} is systemd"
					return 1
				fi
			done

			OK "Agent installed"
			;;

		*)
			error "Invalid value for AGENT_INIT: '${AGENT_INIT}'. Use to 'yes' or 'no'"
			return 1
			;;
	esac

	return 0
}

calculate_required_disk_size() {
	local rootfs="$1"
	local fs_type="$2"
	local block_size="$3"

	local rootfs_size_mb
	rootfs_size_mb=$(du -B 1M -s "${rootfs}" | awk '{print $1}')
	readonly rootfs_size_mb
	local image
	image="$(mktemp)"
	readonly image
	local mount_dir
	mount_dir="$(mktemp -d)"
	readonly mount_dir
	readonly max_tries=20
	readonly increment=10

	for i in $(seq 1 "${max_tries}"); do
		local img_size="$((rootfs_size_mb + (i * increment)))"
		create_disk "${image}" "${img_size}" "${fs_type}" "${rootfs_start}" > /dev/null 2>&1
		if ! device="$(setup_loop_device "${image}")"; then
			continue
		fi

		if ! format_loop "${device}" "${block_size}" "${fs_type}" > /dev/null 2>&1 ; then
			die "Could not format loop device: ${device}"
		fi
		mount "${device}p1" "${mount_dir}"
		avail="$(df -BM --output=avail "${mount_dir}" | tail -n1 | sed 's/[M ]//g')"
		umount "${mount_dir}"
		losetup -d "${device}"

		if [[ "${avail}" -gt "${rootfs_size_mb}" ]]; then
			rmdir "${mount_dir}"
			rm -f "${image}"
			echo "${img_size}"
			return
		fi
	done


	rmdir "${mount_dir}"
	rm -f "${image}"
	error "Could not calculate the required disk size"
}

# Calculate image size based on the rootfs and free space
calculate_img_size() {
	local rootfs="$1"
	local root_free_space_mb="$2"
	local fs_type="$3"
	local block_size="$4"

	local dax_overhead=0
	if [[ "${SKIP_DAX_HEADER:-no}" != "yes" ]]; then
		dax_overhead="${dax_header_sz}"
	fi
	local reserved_size_mb=$((rootfs_start + dax_overhead + rootfs_end))

	disk_size="$(calculate_required_disk_size "${rootfs}" "${fs_type}" "${block_size}")"

	img_size="$((disk_size + reserved_size_mb))"
	if [[ -n "${root_free_space_mb}" ]]; then
		img_size="$((img_size + root_free_space_mb))"
	fi

	remaining="$((img_size % IMAGE_SIZE_ALIGNMENT_MB))"
	if [[ "${remaining}" != "0" ]]; then
		img_size=$((img_size + IMAGE_SIZE_ALIGNMENT_MB - remaining))
	fi

	echo "${img_size}"
}

setup_loop_device() {
	local image="$1"

	# Get the loop device bound to the image file (requires /dev mounted in the
	# image build system and root privileges)
	device=$(losetup -P -f --show "${image}")

	#Refresh partition table
	partprobe -s "${device}" > /dev/null
	# Poll for the block device p1
	for _ in $(seq 1 5); do
		if [[ -b "${device}p1" ]]; then
			echo "${device}"
			return 0
		fi
		sleep 1
	done

	error "File ${device}p1 is not a block device"
	return 1
}

format_loop() {
	local device="$1"
	local block_size="$2"
	local fs_type="$3"
	local mount_dir="$4"

	case "${fs_type}" in
		"${ext4_format}")
			mkfs.ext4 -q -F -b "${block_size}" "${device}p1"
			info "Set filesystem reserved blocks percentage to ${reserved_blocks_percentage}%"
			tune2fs -m "${reserved_blocks_percentage}" "${device}p1"
      return 0
			;;

		"${xfs_format}")
			# DAX and reflink cannot be used together!
			# Explicitly disable reflink, if it fails then reflink
			# is not supported and '-m reflink=0' is not needed.
			if grep -q "unknown option" < <(mkfs.xfs -m reflink=0 -q -f -b size="${block_size}" "${device}p1" 2>&1); then
				mkfs.xfs -q -f -b size="${block_size}" "${device}p1"
			fi
      return 0
    	;;

		*)
			error "Unsupported fs type: ${fs_type}"
			return 1
			;;
	esac
}

create_disk() {
	local image="$1"
	local img_size="$2"
	local fs_type="$3"
	local part_start="$4"

	info "Creating raw disk with size ${img_size}M"
	qemu-img create -q -f raw "${image}" "${img_size}M"
	OK "Image file created"

	# Kata runtime expect an image with just one partition
	# The partition is the rootfs content
	info "Creating partitions"

	if [[ "${rootfs_end}" == "-1" ]]; then
		rootfs_end_unit="s"
	else
		rootfs_end_unit="MiB"
	fi
	if [[ "${MEASURED_ROOTFS}" == "yes" ]]; then
		info "Creating partitions with hash device"
		# The hash data will take less than one percent disk space to store
		hash_start=$(echo "${img_size}" | awk '{print $1 * 0.99}' |cut -d "$(locale decimal_point)" -f 1)
		partition_param="mkpart primary ${fs_type} ${part_start}MiB ${hash_start}MiB "
		partition_param+="mkpart primary ${fs_type} ${hash_start}MiB ${rootfs_end}${rootfs_end_unit} "
		partition_param+="set 1 boot on"
	else
		partition_param="mkpart primary ${fs_type} ${part_start}MiB ${rootfs_end}${rootfs_end_unit}"
	fi

	parted -s -a optimal "${image}" -- \
		   mklabel msdos \
		   "${partition_param}"

	OK "Partitions created"
}

setup_selinux() {
		local mount_dir="$1"
		local agent_bin="$2"

		if [[ "${SELINUX}" == "yes" ]]; then
			if [[ "${AGENT_INIT}" == "yes" ]]; then
				die "Guest SELinux with the agent init is not supported yet"
			fi

			info "Labeling rootfs for SELinux"
			selinuxfs_path="${mount_dir}${SELINUXFS}"
			mkdir -p "${selinuxfs_path}"
			if mountpoint "${SELINUXFS}" > /dev/null && \
				chroot "${mount_dir}" command -v restorecon > /dev/null; then
				mount -t selinuxfs selinuxfs "${selinuxfs_path}"
				chroot "${mount_dir}" restorecon -RF -e "${SELINUXFS}" /
				umount "${selinuxfs_path}"
			else
				die "Could not label the rootfs. Make sure that SELinux is enabled on the host \
  and the rootfs is built with SELINUX=yes"
			fi
		fi
}

setup_systemd() {
		local mount_dir="$1"
		local fs_type="${2:-}"
		# Extension content images (e.g. the gpu extension) carry no /etc and are not
		# bootable systemd rootfses, so there is nothing to set up here.
		if [[ ! -d "${mount_dir}/etc" ]]; then
			info "No /etc in rootfs; skipping systemd machine-id setup"
			return 0
		fi
		info "Creating empty machine-id to allow systemd to bind-mount it"
		touch "${mount_dir}/etc/machine-id"

		# systemd needs writable state even when the image cannot be remounted
		# read-write. Set this up when packing the image so -f erofs works with
		# rootfs directories built without knowing the final filesystem type.
		# Agent-as-init and extension images do not boot the systemd target.
		if [[ "${fs_type}" != "erofs" || "${AGENT_INIT}" == "yes" ||
			! -f "${mount_dir}/usr/lib/systemd/system/kata-containers.target" ||
			"${BUILD_VARIANT}" == nvidia* ]]; then
			return 0
		fi

		mkdir -p "${mount_dir}/var/lib/systemd" \
			"${mount_dir}/etc/systemd/system/local-fs.target.wants"
		cat > "${mount_dir}/etc/systemd/system/var-lib-systemd.mount" <<'EOF'
[Unit]
Description=Volatile systemd state for the read-only guest rootfs
Before=systemd-random-seed.service

[Mount]
What=tmpfs
Where=/var/lib/systemd
Type=tmpfs
Options=mode=0755,nodev,nosuid
EOF
		ln -sf ../var-lib-systemd.mount \
			"${mount_dir}/etc/systemd/system/local-fs.target.wants/var-lib-systemd.mount"
}

# Parse veritysetup output and format as kernel parameters.
# $1: veritysetup format output text
# $2: image path (for error messages)
build_kernel_verity_params() {
	local -r output="$1"
	local -r image="$2"
	local root_hash
	local salt
	local data_blocks
	local data_block_size
	local hash_block_size

	read_verity_field() {
		local -r label="$1"
		local value

		value=$(printf '%s\n' "${output}" | sed -n "s/^${label}:[[:space:]]*//p")
		value="${value// \[*/}"
		[[ -n "${value}" ]] || die "Missing '${label}' in verity output for ${image}"

		echo "${value}"
	}

	root_hash=$(read_verity_field "Root hash")
	salt=$(read_verity_field "Salt")
	data_blocks=$(read_verity_field "Data blocks")
	data_block_size=$(read_verity_field "Data block size")
	hash_block_size=$(read_verity_field "Hash block size")

	printf 'root_hash=%s,salt=%s,data_blocks=%s,data_block_size=%s,hash_block_size=%s' \
		"${root_hash}" \
		"${salt}" \
		"${data_blocks}" \
		"${data_block_size}" \
		"${hash_block_size}"
}

# Write the verity parameters the kernel needs, as printed by veritysetup, to
# the root hash file of the image.
# $1: output of veritysetup format
# $2: image path
write_root_hash_file() {
	local -r verity_output="$1"
	local -r image="$2"
	local -r image_dir=$(dirname "${image}")

	local kernel_verity_params
	kernel_verity_params="$(build_kernel_verity_params "${verity_output}" "${image}")"

	printf '%s\n' "${kernel_verity_params}" > "${image_dir}"/root_hash_"${BUILD_VARIANT}".txt
	OK "Root hash file created for variant: ${BUILD_VARIANT}"
}

# Run veritysetup on an image's rootfs (p1) and hash (p2) partitions,
# then write the resulting verity parameters to a file.
# $1: loop device (e.g. /dev/loop0)
# $2: image path
setup_verity() {
	local -r device="$1"
	local -r image="$2"

	if [[ "${MEASURED_ROOTFS}" != "yes" ]]; then
		return 0
	fi

	# veritysetup creates a regular file where it finds no hash device.
	[[ -b "${device}p2" ]] || die "No hash partition ${device}p2 for ${image}"

	info "veritysetup format rootfs device: ${device}p1, hash device: ${device}p2"
	local verity_output
	verity_output=$(veritysetup format --no-superblock "${device}p1" "${device}p2" 2>&1)

	write_root_hash_file "${verity_output}" "${image}"
}

# Print the start and the size, in bytes, of a partition of an image file.
# $1: image path
# $2: partition number
partition_extent() {
	local -r image="$1"
	local -r number="$2"

	parted -s -m "${image}" unit B print | awk -F: -v number="${number}" \
		'$1 == number { gsub("B", "", $2); gsub("B", "", $4); print $2, $4 }'
}

# Copy a file to a partition of an image file, and check that it got there.
#
# The image file is written to directly. A partition node of a loop device,
# such as /dev/loop0p1, goes away for a moment whenever the partition table is
# read again, which udev does on its own, and a dd that opens it right then
# creates a regular file in /dev and fills that instead of the image.
# $1: file to copy
# $2: image path
# $3: partition number
write_partition() {
	local -r source="$1"
	local -r image="$2"
	local -r number="$3"
	local start size source_size

	read -r start size <<< "$(partition_extent "${image}" "${number}")"
	[[ -n "${start}" && -n "${size}" ]] || die "No partition ${number} in ${image}"

	source_size="$(stat -c "%s" "${source}")"
	(( source_size <= size )) \
		|| die "${source} (${source_size} bytes) does not fit partition ${number} of ${image} (${size} bytes)"

	dd if="${source}" of="${image}" bs=1M oflag=seek_bytes seek="${start}" conv=notrunc,fsync status=none

	cmp -s -n "${source_size}" -i "0:${start}" "${source}" "${image}" \
		|| die "Partition ${number} of ${image} does not hold the content of ${source}"
}

# Run veritysetup on the erofs filesystem of an image, store the hash tree in
# the hash partition (p2) and write the resulting verity parameters to a file.
# $1: erofs filesystem image, already copied to the rootfs partition (p1)
# $2: image path
setup_erofs_verity() {
	local -r fsimage="$1"
	local -r image="$2"

	if [[ "${MEASURED_ROOTFS}" != "yes" ]]; then
		return 0
	fi

	local _start data_size
	read -r _start data_size <<< "$(partition_extent "${image}" 1)"
	[[ -n "${data_size}" ]] || die "No rootfs partition in ${image}"

	# The guest maps the whole partition, so hash all of it: the rest of the
	# partition is zeroes, as create_disk left it.
	truncate -s "${data_size}" "${fsimage}"

	info "veritysetup format rootfs: ${fsimage}"
	local hash_image
	hash_image="$(mktemp)"
	local verity_output
	verity_output=$(veritysetup format --no-superblock "${fsimage}" "${hash_image}" 2>&1)

	write_partition "${hash_image}" "${image}" 2
	rm -f "${hash_image}"

	write_root_hash_file "${verity_output}" "${image}"
}

# Fail unless an image file has an erofs superblock where its rootfs starts.
# $1: image path
# $2: start of the rootfs partition, in MiB
check_erofs_superblock() {
	local -r image="$1"
	local -r start_mb="$2"
	# The superblock is 1024 bytes into the filesystem and starts with the
	# little-endian magic number 0xE0F5E1E2.
	local -r offset=$((start_mb * 1024 * 1024 + 1024))
	local magic

	magic="$(od -An -tx1 -j "${offset}" -N 4 "${image}" | tr -d ' \n')"
	[[ "${magic}" == "e2e1f5e0" ]] \
		|| die "No erofs filesystem at ${start_mb}MiB of ${image}: found '${magic}'"
}

create_rootfs_image() {
	local rootfs="$1"
	local image="$2"
	local img_size="$3"
	local fs_type="$4"
	local block_size="$5"
	local agent_bin="$6"

	create_disk "${image}" "${img_size}" "${fs_type}" "${rootfs_start}"

	if ! device="$(setup_loop_device "${image}")"; then
		die "Could not setup loop device"
	fi

	if ! format_loop "${device}" "${block_size}" "${fs_type}" ""; then
		die "Could not format loop device: ${device}"
	fi

	info "Mounting root partition"
	local mount_dir
	mount_dir=$(mktemp -p "${TMPDIR:-/tmp}" -d osbuilder-mount-dir.XXXX)
	mount "${device}p1" "${mount_dir}"
	OK "root partition mounted"

	info "Copying content from rootfs to root partition"
	cp -a "${rootfs}"/* "${mount_dir}"

	info "Setup SELinux"
	setup_selinux "${mount_dir}" "${agent_bin}"

	sync
	OK "rootfs copied"

	info "Setup systemd"
	setup_systemd "${mount_dir}" "${fs_type}"

	info "Unmounting root partition"
	umount "${mount_dir}"
	OK "Root partition unmounted"

	if [[ "${fs_type}" = "${ext4_format}" ]]; then
		fsck.ext4 -D -y "${device}p1"
	fi

	setup_verity "${device}" "${image}"

	losetup -d "${device}"
	rm -rf "${mount_dir}"
}

create_erofs_rootfs_image() {
	local rootfs="$1"
	local image="$2"
	local block_size="$3"
	local agent_bin="$4"

	if [[ "${block_size}" -ne 4096 ]]; then
		die "Invalid block size for erofs"
	fi

	local mount_dir
	mount_dir=$(mktemp -p "${TMPDIR:-/tmp}" -d osbuilder-mount-dir.XXXX)

	info "Copying content from rootfs to root partition"
	# Preserve the root directory's permissions too: mktemp creates a 0700
	# directory, which would prevent unprivileged services from traversing /.
	cp -a "${rootfs}/." "${mount_dir}/"

	# Include the generated systemd files when applying SELinux labels.
	info "Setup systemd"
	setup_systemd "${mount_dir}" erofs

	info "Setup SELinux"
	setup_selinux "${mount_dir}" "${agent_bin}"

	sync
	OK "rootfs copied"

	local -r fsimage="$(mktemp)"
	# mkfs.erofs defaults to the host page size, 16K on a 64K-page host; the
	# 4K-page guest kernel rejects anything above its own page size.
	mkfs.erofs -b "${block_size}" -zlz4hc -Enoinline_data "${fsimage}" "${mount_dir}"
	local -r img_size="$(stat -c"%s" "${fsimage}")"
	local img_size_mb="$(((("${img_size}" + 1048576) / 1048576) + 1 + "${rootfs_start}"))"

	if [[ "${MEASURED_ROOTFS}" == "yes" ]]; then
		# create_disk places the hash partition at 99% of the disk,
		# so p1 only gets 99% of img_size_mb. Scale up so the erofs
		# data still fits: img_size_mb / 0.99 ≈ img_size_mb * 100 / 99 + 1
		img_size_mb=$(( (img_size_mb * 100 / 99) + 1 ))
	fi

	create_disk "${image}" "${img_size_mb}" "ext4" "${rootfs_start}"

	write_partition "${fsimage}" "${image}" 1
	setup_erofs_verity "${fsimage}" "${image}"

	rm -f "${fsimage}"
	rm -rf "${mount_dir}"

	erofs_img_size_mb="${img_size_mb}"
}

# Give the DAX header image the partitions of the image, moved past the DAX
# header, since the image follows the header in the final image. Recomputing
# them for the larger final image instead could move the partition boundaries,
# away from where the dm-verity hash tree and the root hash expect them.
# $1: image path
# $2: DAX header image path
# $3: parted file system type of the partitions
copy_partitions_after_dax_header() {
	local -r image="$1"
	local -r header_image="$2"
	local -r fs_type="$3"
	local -r shift_sectors=$((dax_header_sz * 1024 * 1024 / 512))
	local -a params=()
	local number start end flags

	# parted -m prints lines like "1:2048s:200703s:198656s:ext4::boot;".
	while IFS=: read -r number start end _ _ _ flags; do
		[[ "${number}" =~ ^[0-9]+$ ]] || continue
		params+=(mkpart primary "${fs_type}"
			"$((${start%s} + shift_sectors))s" "$((${end%s} + shift_sectors))s")
		[[ "${flags}" == *boot* ]] && params+=(set "${number}" boot on)
	done < <(parted -s -m "${image}" unit s print)

	(( ${#params[@]} > 0 )) || die "No partitions in ${image}"

	parted -s -a none "${header_image}" -- mklabel msdos "${params[@]}"
}

set_dax_header() {
	local image="$1"
	local img_size="$2"
	local fs_type="$3"
	local nsdax_bin="$4"

	local header_image="${image}.header"
	local dax_image="${image}.dax"
	rm -f "${dax_image}" "${header_image}"

	# parted doesn't recognize erofs as a partition type, use ext4 as the
	# partition label -- it's just metadata and doesn't affect the contents.
	local parted_fs_type="${fs_type}"
	if [[ "${fs_type}" == "erofs" ]]; then
		parted_fs_type="ext4"
	fi
	info "Creating raw disk with size ${img_size}M"
	qemu-img create -q -f raw "${header_image}" "${img_size}M"
	copy_partitions_after_dax_header "${image}" "${header_image}" "${parted_fs_type}"

	dax_header_bytes=$((dax_header_sz * 1024 * 1024))
	dax_alignment_bytes=$((dax_alignment * 1024 * 1024))
	info "Set DAX metadata"
	# Set metadata header
	# Issue: https://github.com/kata-containers/osbuilder/issues/240
	if [[ -z "${nsdax_bin}" ]] ; then
		nsdax_bin="${script_dir}/nsdax"
		gcc -O2 "${script_dir}/nsdax.gpl.c" -o "${nsdax_bin}"
		# shellcheck disable=SC2064
		trap "rm ${nsdax_bin}" EXIT
	fi
	"${nsdax_bin}" "${header_image}" "${dax_header_bytes}" "${dax_alignment_bytes}"
	sync

	touch "${dax_image}"
	# Copy MBR #1 + DAX metadata
	dd if="${header_image}" of="${dax_image}" bs="${dax_header_sz}M" count=1
	# Copy MBR #2 + Rootfs
	dd if="${image}" of="${dax_image}" oflag=append conv=notrunc
	# final image
	mv "${dax_image}" "${image}"
	sync

	rm -f "${dax_image}" "${header_image}"
}

# Populate a read-only ext4 filesystem without mounting it. The partition starts
# at the DAX huge-page alignment used by virtio-pmem.
create_readonly_ext4_image() (
	local source_root="$1" image="$2"
	local work tree part tree_kib inodes part_bytes raw_bytes image_bytes
	local alignment_bytes=$((dax_alignment * 1024 * 1024))
	local start_sector=$((alignment_bytes / 512))
	work=$(mktemp -d)
	trap 'rm -rf "${work}"' EXIT
	tree="${work}/tree"
	part="${work}/part.ext4"
	export SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-1700000000}"
	cp -a "${source_root}" "${tree}"
	# Avoid builder-dependent access times in the filesystem metadata.
	find "${tree}" -exec touch -h -a -d "@${SOURCE_DATE_EPOCH}" {} +

	tree_kib=$(find "${tree}" -printf '%y %s\n' |
		awk '{ kib += ($1 == "f") ? int(($2 + 4095) / 4096) * 4 : 4 } END { print kib }')
	inodes=$(( $(find "${tree}" | wc -l) + 256 ))
	truncate -s "$((tree_kib + tree_kib / 4 + 16 * 1024))K" "${part}"
	mkfs.ext4 -q -F -b 4096 -m 0 -N "${inodes}" -O ^has_journal \
		-U 00000000-0000-4000-8000-000000000001 \
		-E root_owner=0:0,hash_seed=00000000-0000-4000-8000-000000000002 \
		-d "${tree}" "${part}"
	e2fsck -fn "${part}"
	resize2fs -M "${part}"
	# Match Substrate's data=ordered mount option without a journal.
	tune2fs -o journal_data_ordered "${part}"

	part_bytes=$(stat -c %s "${part}")
	raw_bytes=$((alignment_bytes + part_bytes))
	image_bytes=$(( (raw_bytes + alignment_bytes - 1) / alignment_bytes * alignment_bytes ))
	truncate -s 0 "${image}"
	truncate -s "${image_bytes}" "${image}"
	sfdisk --quiet "${image}" <<EOF
label: dos
label-id: 0x65a39876
unit: sectors
start=${start_sector}, size=$((part_bytes / 512)), type=83
EOF
	dd if="${part}" of="${image}" bs=512 seek="${start_sector}" conv=notrunc status=none
	e2fsck -fn "${image}?offset=${alignment_bytes}"
	info "Created read-only ext4 image: $((image_bytes / 1048576)) MiB"
)

main() {
	# variables that can be overwritten by environment variables
	local agent_bin="${AGENT_BIN:-kata-agent}"
	local agent_init="${AGENT_INIT:-no}"
	local fs_type="${FS_TYPE:-${ext4_format}}"
	local image="${IMAGE:-kata-containers.img}"
	local block_size="${BLOCK_SIZE:-4096}"
	local root_free_space="${ROOT_FREE_SPACE:-}"
	local nsdax_bin="${NSDAX_BIN:-}"

	while getopts "ho:r:f:" opt
	do
		case "${opt}" in
			h)	usage; return 0;;
			o)	image="${OPTARG}" ;;
			r)	root_free_space="${OPTARG}" ;;
			f)	fs_type="${OPTARG}" ;;
			*) break ;;
		esac
	done

	shift $(( OPTIND - 1 ))
	rootfs="$(readlink -f "$1")"
	if [[ -z "${rootfs}" ]]; then
		usage
		exit 0
	fi

	local container_engine
	if [[ -n "${USE_DOCKER}" ]]; then
		container_engine="docker"
	elif [[ -n "${USE_PODMAN}" ]]; then
		container_engine="podman"
	fi

	if [[ -n "${container_engine}" ]]; then
		build_with_container "${rootfs}" \
			"${image}" "${fs_type}" "${block_size}" \
			"${root_free_space}" "${agent_bin}" \
			"${agent_init}" "${container_engine}" \
			"${nsdax_bin}"
		exit $?
	fi

	if [[ "${SKIP_ROOTFS_CHECK:-no}" != "yes" ]]; then
		if ! check_rootfs "${rootfs}" ; then
			die "Invalid rootfs"
		fi
	fi

	if [[ "${BUILD_VARIANT}" == substrate ]]; then
		[[ "${fs_type}" == ext4 && "${block_size}" == 4096 ]] \
			|| die "Substrate requires ext4 with 4096-byte blocks"
		[[ "${SELINUX}" == no && "${MEASURED_ROOTFS}" == no ]] \
			|| die "Substrate does not support SELinux or measured rootfs images"
		create_readonly_ext4_image "${rootfs}" "${image}"
		return
	fi

	local skip_dax="${SKIP_DAX_HEADER:-no}"
	local dax_overhead=0
	if [[ "${skip_dax}" != "yes" ]]; then
		dax_overhead="${dax_header_sz}"
	fi

	if [[ "${fs_type}" == 'erofs' ]]; then
		# mkfs.erofs accepts an src root dir directory as an input
		# rather than some device, so no need to guess the device dest size first.
		create_erofs_rootfs_image "${rootfs}" "${image}" \
						"${block_size}" "${agent_bin}"
		rootfs_img_size="${erofs_img_size_mb}"
		img_size=$((rootfs_img_size + dax_overhead))
	else
		img_size=$(calculate_img_size "${rootfs}" "${root_free_space}" \
			"${fs_type}" "${block_size}")

		# the first 2M are for the first MBR + NVDIMM metadata and were already
		# considered in calculate_img_size
		rootfs_img_size=$((img_size - dax_overhead))
		create_rootfs_image "${rootfs}" "${image}" "${rootfs_img_size}" \
						"${fs_type}" "${block_size}" "${agent_bin}"
	fi

	if [[ "${skip_dax}" != "yes" ]]; then
		# insert at the beginning of the image the MBR + DAX header
		set_dax_header "${image}" "${img_size}" "${fs_type}" "${nsdax_bin}"
	fi

	if [[ "${fs_type}" == 'erofs' ]]; then
		check_erofs_superblock "${image}" "$((dax_overhead + rootfs_start))"
	fi

	# shellcheck disable=SC2154
	chown "${USER}:${GROUP}" "${image}"
}

main "$@"
