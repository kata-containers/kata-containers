#!/usr/bin/env bash
# Copyright (c) 2026 NVIDIA Corporation
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
cd "${script_dir}/../../.."

target=${1:-$(rustc -vV | sed -n 's/^host: //p')}
workdir=$(mktemp -d)
trap 'rm -rf "${workdir}"' EXIT

backend_features() {
	cargo tree --locked -p runtime-rs --target "${target}" \
		--edges normal,build --prefix none --format '{p} [{f}]' "$@" \
		> "${workdir}/tree"
	sed -n 's/^hypervisor .* \[\([^]]*\)\].*/\1/p' "${workdir}/tree" | sort -u
}

# Defaults must retain every backend that was enabled before explicit selection.
defaults=$(backend_features)
for backend in cloud-hypervisor firecracker qemu remote; do
	case ",${defaults}," in
		*,"${backend}",*) ;;
		*) echo "Default build is missing ${backend}: ${defaults}" >&2; exit 1 ;;
	esac
done

# Inspect production and build edges only: unit tests may use QEMU fixtures.
for backend in cloud-hypervisor dragonball firecracker openvmm qemu remote; do
	selected=$(backend_features --no-default-features --features "${backend}")
	if [[ "${selected}" != "${backend}" ]]; then
		echo "${backend}-only build enables unexpected backends: ${selected}" >&2
		exit 1
	fi

	for package in ch-config dragonball qapi qapi-qmp qapi-spec; do
		case "${backend}:${package}" in
			cloud-hypervisor:ch-config|dragonball:dragonball|qemu:qapi*) continue ;;
		esac
		if grep -q "^${package} v" "${workdir}/tree"; then
			echo "${backend}-only build includes ${package}" >&2
			exit 1
		fi
	done
done

echo "Backend feature isolation verified for ${target}"
