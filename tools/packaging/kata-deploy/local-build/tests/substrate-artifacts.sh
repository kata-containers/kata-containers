#!/usr/bin/env bash
# Copyright (c) 2026 NVIDIA Corporation
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

builder=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
repo=$(cd "${builder}/../../../.." && pwd)
# shellcheck source=/dev/null
source "${builder}/kata-release-tarball-inputs.sh"
work=$(mktemp -d)
trap 'rm -rf "${work}"' EXIT
mkdir -p "${work}/components"
fixture() {
	local component=$1 path=$2
	mkdir -p "${work}/${component}/$(dirname "${path}")"
	printf '%s\n' "${component}" > "${work}/${component}/${path}"
	tar --zstd -cf "${work}/components/kata-static-${component}.tar.zst" -C "${work}/${component}" .
}
kernel_dir=opt/kata/share/kata-containers
kernel_fixture() {
	local component=$1 image suffix directory
	suffix=${component#kernel}
	directory="${work}/${component}/${kernel_dir}"
	mkdir -p "${directory}"
	for image in vmlinux vmlinuz; do
		printf '%s\n' "${component}" > "${directory}/${image}-test${suffix}"
		ln -s "${image}-test${suffix}" "${directory}/${image}${suffix}.container"
	done
	tar --zstd -cf "${work}/components/kata-static-${component}.tar.zst" -C "${work}/${component}" .
}

check_kernel() {
	local directory=$1 component=$2 image link suffix
	suffix=${component#kernel}
	for image in vmlinux vmlinuz; do
		link="${directory}/${image}${suffix}.container"
		if [[ ! -L "${link}" || $(readlink "${link}") != "${image}-test${suffix}" ]] ||
			! cmp -s "${link}" "${work}/${component}/${kernel_dir}/${image}-test${suffix}"; then
			echo "Broken or overwritten kernel in archive: ${link}" >&2
			exit 1
		fi
	done
}

fixture agent-substrate usr/bin/kata-agent
fixture rootfs-image-substrate "${kernel_dir}/kata-containers-substrate.img"
kernel_fixture kernel
kernel_fixture kernel-pvm-experimental
qboot=opt/kata/share/kata-qemu/qemu/qboot.rom
fixture qemu "${qboot}"
config_dir=opt/kata/share/defaults/kata-containers/runtime-rs
base_config=configuration-qemu-runtime-rs.toml
pvm_config=configuration-qemu-pvm-runtime-rs.toml
mkdir -p "${work}/shim-v2-rust/${config_dir}"
cat > "${work}/shim-v2-rust/${config_dir}/${base_config}" <<'CONFIG'
[hypervisor.qemu]
kernel = "/opt/kata/share/kata-containers/vmlinux.container"
firmware = ""
cpu_features = "pmu=off"

[hypervisor.qemu.factory]
vm_template = false
CONFIG

for arch in amd64 arm64; do
	shim="${work}/shim-v2-rust-${arch}"
	cp -a "${work}/shim-v2-rust" "${shim}"
	if [[ "${arch}" == amd64 ]]; then
		cat > "${shim}/${config_dir}/${pvm_config}" <<'CONFIG'
[hypervisor.qemu]
kernel = "/opt/kata/share/kata-containers/vmlinux-pvm-experimental.container"
firmware = "/opt/kata/share/kata-qemu/qemu/qboot.rom"
cpu_features = "pmu=off,host-phys-bits=on,host-phys-bits-limit=43"

[hypervisor.qemu.factory]
vm_template = false
CONFIG
	fi
	tar --zstd -cf "${work}/components/kata-static-shim-v2-rust.tar.zst" -C "${shim}" .

	# Build the remaining components as tiny fixtures so all three archives share inputs.
	while read -r name; do
		[[ -f "${work}/components/${name}" ]] && continue
		component=${name#kata-static-}
		component=${component%.tar.zst}
		fixture "${component}" "opt/kata/share/fixtures/${component}"
	done < <({ kata_static_tarball_inputs "${arch}"; kata_go_tarball_inputs "${arch}"; } | sort -u)
	(
		cd "${work}"
		RELEASE=yes bash "${builder}/kata-deploy-merge-release-tarballs.sh" components "${repo}/versions.yaml" "${arch}" > merge.log
	)
	for archive in kata-static kata-go-static; do
		tar --zstd -tf "${work}/${archive}.tar.zst" > "${work}/${archive}.contents"
		if grep -E 'substrate|usr/bin/kata-agent' "${work}/${archive}.contents"; then
			echo "Substrate leaked into ${archive} for ${arch}" >&2
			exit 1
		fi
	done

	mkdir "${work}/release-${arch}"
	tar --zstd -xf "${work}/kata-static.tar.zst" -C "${work}/release-${arch}"
	check_kernel "${work}/release-${arch}/${kernel_dir}" kernel
	release="${work}/release-${arch}"
	cmp "${release}/${config_dir}/${base_config}" "${work}/shim-v2-rust/${config_dir}/${base_config}"
	without_pvm=(kata-go-static kata-static-substrate)
	if [[ "${arch}" == amd64 ]]; then
		check_kernel "${work}/release-${arch}/${kernel_dir}" kernel-pvm-experimental
		[[ -s "${release}/${qboot}" ]]
		cmp "${release}/${config_dir}/${pvm_config}" "${shim}/${config_dir}/${pvm_config}"
	else
		without_pvm+=(kata-static)
	fi
	for archive in "${without_pvm[@]}"; do
		tar --zstd -tf "${work}/${archive}.tar.zst" > "${work}/${archive}.contents"
		if grep -E 'pvm-experimental|configuration-qemu-pvm-' "${work}/${archive}.contents"; then
			echo "PVM kernel or configuration leaked into ${archive} for ${arch}" >&2
			exit 1
		fi
	done

	mkdir "${work}/guest-${arch}"
	tar --zstd -xf "${work}/kata-static-substrate.tar.zst" -C "${work}/guest-${arch}"
	[[ $(find "${work}/guest-${arch}" -type f | wc -l) == 5 ]]
	[[ -f "${work}/guest-${arch}/opt/kata/versions.yaml" ]]
	[[ ! -d "${work}/guest-${arch}/opt/kata/bin" && ! -d "${work}/guest-${arch}/usr" ]]
	bash "${repo}/tests/integration/substrate/extract-artifacts.sh" \
		"${work}/kata-static-substrate.tar.zst" "${work}/assets-${arch}"
	[[ $(cat "${work}/assets-${arch}/vmlinux") == kernel ]]
	[[ $(cat "${work}/assets-${arch}/rootfs.img") == rootfs-image-substrate ]]
	(cd "${work}/assets-${arch}"; sha256sum -c SHA256SUMS)
done

mkdir -p "${work}/bare-merge/components"
bare_components="${work}/bare-merge/components"
bare_tarball="${work}/bare-merge/kata-static.tar.zst"
tar --zstd -cf "${bare_components}/kata-static-shim-v2-rust.tar.zst" -C "${work}/shim-v2-rust-amd64" .
cp "${work}/components/kata-static-qemu.tar.zst" "${bare_components}/"
if RELEASE=yes bash "${builder}/kata-deploy-merge-builds.sh" "${bare_components}" "" "${bare_tarball}" \
	> "${work}/bare-missing-pvm-kernel.log" 2>&1; then
	echo 'Bare merge must not ship the PVM configuration without its kernel' >&2
	exit 1
fi
grep -Fq 'Missing PVM kernel:' "${work}/bare-missing-pvm-kernel.log"
[[ ! -e "${bare_tarball}" ]]

cp "${work}/components/kata-static-kernel-pvm-experimental.tar.zst" "${bare_components}/"
RELEASE=yes bash "${builder}/kata-deploy-merge-builds.sh" "${bare_components}" "" "${bare_tarball}" \
	> "${work}/bare-complete-pvm.log" 2>&1
[[ -s "${bare_tarball}" ]]

mkdir "${work}/missing-qboot"
if RELEASE=yes bash "${builder}/kata-deploy-merge-builds.sh" "${work}/components" "" \
	"${work}/missing-qboot/kata-static.tar.zst" \
	"kata-static-kernel-pvm-experimental.tar.zst kata-static-qemu-no-shared-fs.tar.zst kata-static-shim-v2-rust.tar.zst" \
	> "${work}/missing-qboot.log" 2>&1; then
	echo 'PVM configuration must not ship without qboot' >&2
	exit 1
fi
grep -Fq 'Missing qboot firmware:' "${work}/missing-qboot.log"
[[ ! -e "${work}/missing-qboot/kata-static.tar.zst" ]]

# The arm64 shim above contains the ordinary QEMU config, but no PVM config.
mkdir "${work}/missing-pvm-config"
if RELEASE=yes bash "${builder}/kata-deploy-merge-builds.sh" "${work}/components" "" \
	"${work}/missing-pvm-config/kata-static.tar.zst" \
	"kata-static-kernel-pvm-experimental.tar.zst kata-static-qemu.tar.zst kata-static-shim-v2-rust.tar.zst" \
	> "${work}/missing-pvm-config.log" 2>&1; then
	echo 'PVM release must include the configuration from the Rust shim' >&2
	exit 1
fi
grep -Fq 'Missing runtime-rs QEMU PVM configuration:' "${work}/missing-pvm-config.log"

for arch in ppc64le s390x; do
	if { kata_static_tarball_inputs "${arch}"; kata_go_tarball_inputs "${arch}"; } |
		grep -Fx 'kata-static-kernel-pvm-experimental.tar.zst'; then
		echo "PVM kernel selected for ${arch}" >&2
		exit 1
	fi
done

# Validate all release commands without contacting GitHub.
mkdir "${work}/bin"
cat > "${work}/bin/gh" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
[[ $1 == release && $2 == upload && $# == 4 ]]
[[ $4 == "${TEST_ASSET_PREFIX}-${3}-${TEST_ARCH}.tar.zst" && -f $4 ]]
printf '%s\n' "$3" > "${TEST_GH_CALL}"
MOCK
chmod +x "${work}/bin/gh"
export TEST_GH_CALL="${work}/uploaded" TEST_ASSET_PREFIX TEST_ARCH
while read -r action tarball_env_var TEST_ASSET_PREFIX; do
	for TEST_ARCH in amd64 arm64; do
		cp "${work}/kata-static.tar.zst" "${work}/upload.tar.zst"
		(
			cd "${work}"
			env PATH="${work}/bin:${PATH}" GH_TOKEN=test ARCHITECTURE="${TEST_ARCH}" \
				"${tarball_env_var}=${work}/upload.tar.zst" \
				bash "${repo}/tools/packaging/release/release.sh" "${action}"
		)
		[[ $(cat "${work}/uploaded") == "$(cat "${repo}/VERSION")" ]]
		[[ ! -f "${work}/upload.tar.zst" ]]
		rm "${work}/uploaded"
		if env -u "${tarball_env_var}" PATH="${work}/bin:${PATH}" \
			GH_TOKEN=test ARCHITECTURE="${TEST_ARCH}" \
			bash "${repo}/tools/packaging/release/release.sh" "${action}" > "${work}/missing-env.log" 2>&1; then
			echo "${action} must reject an unset ${tarball_env_var}" >&2
			exit 1
		fi
		grep -q "${tarball_env_var}.*environment variable is required" "${work}/missing-env.log"
		[[ ! -f "${work}/uploaded" ]]
	done
done <<'CASES'
upload-kata-static-tarball KATA_STATIC_TARBALL kata-static
upload-kata-substrate-static-tarball KATA_SUBSTRATE_STATIC_TARBALL kata-static-substrate
upload-kata-go-static-tarball KATA_GO_STATIC_TARBALL kata-go-static
upload-kata-tools-static-tarball KATA_TOOLS_STATIC_TARBALL kata-tools-static
CASES
rm "${work}/components/kata-static-kernel.tar.zst"
if RELEASE=yes bash "${builder}/kata-deploy-merge-builds.sh" "${work}/components" "" \
	"${work}/incomplete.tar.zst" "$(kata_substrate_tarball_inputs arm64)" > "${work}/missing-kernel.log" 2>&1; then
	echo 'Missing kernel must fail the guest archive build' >&2
	exit 1
fi
if kata_substrate_tarball_inputs s390x > "${work}/unsupported.log" 2>&1; then
	echo 'Unsupported Substrate architecture must fail' >&2
	exit 1
fi
echo 'PVM and Substrate archive isolation, kernel symlinks, qboot, and release checks passed'
