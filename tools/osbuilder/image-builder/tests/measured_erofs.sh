#!/usr/bin/env bash
# Copyright (c) 2026 Microsoft Corporation
# SPDX-License-Identifier: Apache-2.0
#
# Check that a measured erofs image verifies against its root hash file after
# the DAX header is added. The payload size makes the erofs image 99 MiB, a
# size at which recomputing the partition table for the larger final image
# used to move the hash partition. Requires root, erofs-utils and veritysetup.

set -euo pipefail

builder=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/image_builder.sh
work=$(mktemp -d)
trap 'rm -rf "${work}"' EXIT
rootfs="${work}/rootfs"
mkdir -p "${rootfs}/usr/bin" "${rootfs}/usr/sbin"
ln -s usr/sbin "${rootfs}/sbin"
printf '#!/bin/sh\nexit 0\n' > "${rootfs}/usr/bin/kata-agent"
chmod +x "${rootfs}/usr/bin/kata-agent"
ln -s ../bin/kata-agent "${rootfs}/usr/sbin/init"
# Incompressible, so that the erofs image size follows the payload size.
head -c $((95 * 1024 * 1024 + 300 * 1024)) /dev/urandom > "${rootfs}/payload"

# Not inherited from the image build this may run before.
export AGENT_INIT=yes MEASURED_ROOTFS=yes BUILD_VARIANT=test
export SELINUX=no SKIP_DAX_HEADER=no SKIP_ROOTFS_CHECK=no
unset USE_DOCKER USE_PODMAN
image="${work}/image.img"
bash "${builder}" -f erofs -o "${image}" "${rootfs}"

# 99 MiB of erofs image plus the DAX header.
[[ $(stat -c %s "${image}") == $((101 * 1024 * 1024)) ]]

extent() {
	parted -s -m "${image}" unit B print | awk -F: -v number="$1" \
		'$1 == number { gsub("B", "", $2); gsub("B", "", $4); print $2, $4 }'
}

read -r data_start data_size <<< "$(extent 1)"
read -r hash_start hash_size <<< "$(extent 2)"
dd if="${image}" of="${work}/data" bs=1M iflag=skip_bytes,count_bytes \
	skip="${data_start}" count="${data_size}" status=none
dd if="${image}" of="${work}/hash" bs=1M iflag=skip_bytes,count_bytes \
	skip="${hash_start}" count="${hash_size}" status=none

params=$(cat "${work}/root_hash_test.txt")
field() {
	tr ',' '\n' <<< "${params}" | sed -n "s/^$1=//p"
}

data_blocks=$(field data_blocks)
data_block_size=$(field data_block_size)
# The guest maps exactly data_blocks of partition 1.
[[ $((data_blocks * data_block_size)) -le "${data_size}" ]]

veritysetup verify --no-superblock \
	--data-blocks="${data_blocks}" \
	--data-block-size="${data_block_size}" \
	--hash-block-size="$(field hash_block_size)" \
	--salt="$(field salt)" \
	"${work}/data" "${work}/hash" "$(field root_hash)"

echo 'Measured erofs image checks passed'
