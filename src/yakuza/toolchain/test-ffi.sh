#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Runs the FFI layer's two built programs in CI (Phase 16 plan §5.2,
# the boundary/FFI legs as 16-02 can run them): the proved ffi_probe
# (exit 0 is its verdict-carrying smoke) and the unproved ffi_selftest
# (one TAP line per observable case against the real foreign side).
# Run from src/yakuza after `bazel build //...`.
set -euo pipefail

probe="bazel-bin/ffi_probe/ffi_probe"
selftest="bazel-bin/ffi_selftest/ffi_selftest"
for binary in "${probe}" "${selftest}"; do
  [[ -x "${binary}" ]] || { echo "test-ffi: ${binary} was not built" >&2; exit 1; }
done

"${probe}"
echo "test-ffi: ffi_probe exited 0"
"${selftest}"
echo "test-ffi: ffi_selftest passed"
