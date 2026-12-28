#!/usr/bin/env bash
# Copyright (c) 2026 Yakuza authors
#
# SPDX-License-Identifier: Apache-2.0
#
# Checks guest-grant.sh against the signature that the guest agent's tests accept, so that the
# script and the guest cannot drift apart. Needs jq and openssl 3.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
script="${root}/guest_grant/guest-grant.sh"
agent="${root}/../agent/src/yakuza_admission.rs"
work="$(mktemp -d)"
trap 'rm -rf -- "${work}"' EXIT

passed=0
ok() {
  passed=$((passed + 1))
  echo "ok: $1"
}
not_ok() {
  echo "not ok: $1" >&2
  exit 1
}
refuses() {
  local why="$1"
  shift
  if "${script}" "$@" >"${work}/out" 2>"${work}/err"; then
    not_ok "${why} was accepted"
  fi
  [[ ! -s "${work}/out" ]] || not_ok "${why} was refused but something was written"
  ok "refuses ${why}"
}

# The values the agent's test holds.
constant() { sed -n "s/^ *const $1: &str = \"\([0-9a-f]*\)\";\$/\1/p" "${agent}"; }
expected_key="$(constant OPENSSL_KEY)"
expected_grant="$(constant OPENSSL_GRANT)"
[[ "${#expected_key}" == 64 && "${#expected_grant}" == 128 ]] ||
  not_ok "the agent's test values were not found"

# A key file whose secret is 32 bytes of 1. The test owner, never anyone's own.
public="${expected_key}"
json() {
  local hex="$1" i out=()
  for ((i = 0; i < ${#hex}; i += 2)); do out+=("$((16#${hex:i:2}))"); done
  local IFS=,
  echo "[${out[*]}]"
}
secret="$(printf '01%.0s' {1..32})"
(umask 077 && json "${secret}${public}" >"${work}/key.json")

authority="$(printf 'a%.0s' {1..64})"
image="docker.io/library/nginx@sha256:$(printf '2%.0s' {1..64})"
deploy="$(printf 'yakuza-deploy-v1\n%s\n' "${image}" | sha256sum | cut -d' ' -f1)"

[[ "$("${script}" public "${work}/key.json")" == "${expected_key}" ]] ||
  not_ok "the public key differs from the agent's test"
ok "gives the public key"
[[ "$("${script}" sign "${work}/key.json" "${authority}" "${deploy}")" == "${expected_grant}" ]] ||
  not_ok "the signature differs from the agent's test"
ok "gives the signature the guest accepts"

refuses "an authority that is not one" sign "${work}/key.json" "${authority^^}" "${deploy}"
refuses "a deploy that is not one" sign "${work}/key.json" "${authority}" "${deploy:1}"
refuses "a key file that is not there" public "${work}/none.json"
ln -s key.json "${work}/link.json"
refuses "a link to a key file" public "${work}/link.json"
cp "${work}/key.json" "${work}/open.json"
chmod 644 "${work}/open.json"
refuses "a key file others can read" public "${work}/open.json"
(umask 077 && json "${secret}" >"${work}/short.json")
refuses "a key file that is too short" public "${work}/short.json"
(umask 077 && json "${secret}${secret}" >"${work}/mixed.json")
refuses "a key file whose halves differ" public "${work}/mixed.json"
(umask 077 && echo '"text"' >"${work}/text.json")
refuses "a key file that is not a list" public "${work}/text.json"
refuses "an unknown command" verify "${work}/key.json"
refuses "a missing argument" sign "${work}/key.json" "${authority}"

echo "guest-grant: all ${passed} checks passed"
