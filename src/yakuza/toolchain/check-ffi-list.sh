#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# The FFI list leg (Phase 16 plan §5.2): FFI-LIST.txt, the extern
# declarations in ffi_shim/src/lib.rt and the .axioms output of the
# ffi_probe verdict must name exactly the same set of foreign calls.
# Any drift — a call listed but not declared, declared but not listed,
# or assumed by the verdict but in neither — fails.
#
# Usage: check-ffi-list.sh <path-to-ffi_probe.verdict.axioms>
# Run from src/yakuza (the rattle job's working directory).
set -euo pipefail

axioms_file="${1:?usage: check-ffi-list.sh <ffi_probe.verdict.axioms>}"
list_file="ffi_shim/FFI-LIST.txt"
decl_file="ffi_shim/src/lib.rt"

[[ -f "${axioms_file}" ]] || { echo "check-ffi-list: no axioms file at ${axioms_file}" >&2; exit 1; }
[[ -f "${list_file}" ]] || { echo "check-ffi-list: no ${list_file}" >&2; exit 1; }

listed="$(grep -v '^#' "${list_file}" | awk 'NF { print $1 }' | sort -u)"
declared="$(grep -o 'fn yakuza_ffi_[a-z_]*' "${decl_file}" | sed 's/^fn //' | sort -u)"
assumed="$(grep -o 'ffi_shim::yakuza_ffi_[a-z_]*' "${axioms_file}" | sed 's/^ffi_shim:://' | sort -u)"

fail=0
if [[ "${listed}" != "${declared}" ]]; then
  echo "check-ffi-list: FFI-LIST and the declarations differ:" >&2
  diff <(echo "${listed}") <(echo "${declared}") >&2 || true
  fail=1
fi
if [[ "${listed}" != "${assumed}" ]]; then
  echo "check-ffi-list: FFI-LIST and the verdict's axioms differ:" >&2
  diff <(echo "${listed}") <(echo "${assumed}") >&2 || true
  fail=1
fi
[[ "${fail}" -eq 0 ]] || exit 1
count="$(echo "${listed}" | wc -l)"
echo "check-ffi-list: ${count} foreign calls, identical in the list, the declarations and the axioms"
