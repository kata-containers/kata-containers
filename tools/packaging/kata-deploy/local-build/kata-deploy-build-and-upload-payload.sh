#!/usr/bin/env bash
#
# Copyright 2022 Intel
#
# SPDX-License-Identifier: Apache-2.0
#

[[ -z "${DEBUG}" ]] || set -x
set -o errexit
set -o nounset
set -o pipefail
set -o errtrace

SCRIPT_DIR="$(cd "$(dirname "${0}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../../.." && pwd)"

# shellcheck source=tools/packaging/scripts/lib.sh
source "${REPO_ROOT}/tools/packaging/scripts/lib.sh"

REGISTRY="${1:-"quay.io/kata-containers/kata-deploy"}"
TAG="${2:-}"
ARTIFACTS_BUILD_DIR="${3:-${REPO_ROOT}/tools/packaging/kata-deploy/local-build/build}"
# PUSH_IMAGE=false loads the image instead of pushing it.
PUSH_IMAGE="${PUSH_IMAGE:-true}"

KATA_DEPLOY_DIR="${REPO_ROOT}/tools/packaging/kata-deploy"
ARTIFACTS_STAGE_DIR="${KATA_DEPLOY_DIR}/kata-artifacts"

# Stage the component tarballs into a directory that is visible to the
# Docker build context (local-build/ is excluded via .dockerignore).
mkdir -p "${ARTIFACTS_STAGE_DIR}"
cp "${ARTIFACTS_BUILD_DIR}"/kata-static-*.tar.zst "${ARTIFACTS_STAGE_DIR}/"
cp "${ARTIFACTS_BUILD_DIR}"/kata-deploy-static-*.tar.zst "${ARTIFACTS_STAGE_DIR}/"

cleanup() {
	rm -rf "${ARTIFACTS_STAGE_DIR}"
}
trap cleanup EXIT

# Match the version metadata in the merged release tarballs. Release builds
# can run before the tag is published; development builds identify the commit.
if [[ "${RELEASE:-no}" == "yes" ]]; then
	cp "${REPO_ROOT}/VERSION" "${ARTIFACTS_STAGE_DIR}/VERSION"
else
	git -C "${REPO_ROOT}" describe --tags > "${ARTIFACTS_STAGE_DIR}/VERSION"
fi

pushd "${REPO_ROOT}"

arch=$(arch_to_golang)
# Disable provenance and SBOM so each tag is a single image manifest. quay.io rejects
# pushing multi-arch manifest lists that include attestation manifests ("manifest invalid").
PLATFORM="linux/${arch}"
COMMIT_TAG="kata-containers-$(git -C "${REPO_ROOT}" rev-parse HEAD)-${arch}"
IMAGE_TAG="${REGISTRY}:${COMMIT_TAG}"

DOCKERFILE="${REPO_ROOT}/tools/packaging/kata-deploy/Dockerfile"

OUTPUT="--push"
if [[ "${PUSH_IMAGE}" == "false" ]]; then
	OUTPUT="--load"
fi

echo "Building the kata-deploy image"
docker buildx build --platform "${PLATFORM}" --provenance false --sbom false \
	-f "${DOCKERFILE}" \
	--tag "${IMAGE_TAG}" ${TAG:+--tag "${REGISTRY}:${TAG}"} "${OUTPUT}" .

popd
