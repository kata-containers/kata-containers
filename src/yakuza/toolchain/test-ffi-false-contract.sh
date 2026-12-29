#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# The deliberately-false-contract leg (Phase 16 plan §5.2, the Phase 3
# pattern): the ffi_false_contract crate's contract is false, so
# building it must fail. This leg passes only if the build fails; a
# build that succeeds means the proof system accepted a false
# contract, and the leg goes red. The crate is tagged `manual`, so
# the ordinary //... build never builds it.
# Run from src/yakuza (the rattle job's working directory).
set -euo pipefail

bazelrc=()
if [[ -f user.bazelrc ]]; then
  bazelrc=(--bazelrc="$PWD/user.bazelrc")
fi

log="$(mktemp)"
if bazel "${bazelrc[@]}" build //ffi_false_contract:ffi_false_contract >"${log}" 2>&1; then
  echo "test-ffi-false-contract: the false contract BUILT — the proof system accepted it" >&2
  cat "${log}" >&2
  rm -f "${log}"
  exit 1
fi
echo "test-ffi-false-contract: the false contract failed to build, as designed"
grep -m1 -i "error\|fail" "${log}" || true
rm -f "${log}"
