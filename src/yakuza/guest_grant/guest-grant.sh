#!/usr/bin/env bash
# Copyright (c) 2026 Yakuza authors
#
# SPDX-License-Identifier: Apache-2.0
#
# Signs a deploy for a gated guest, with the owner's Solana key file. Nothing is sent anywhere:
# openssl signs on this machine.
#
#   guest-grant.sh public <keypair-file>                        the public key the guest image holds
#   guest-grant.sh sign <keypair-file> <authority> <deploy>     the pod's guest-grant annotation
#
# The guest accepts an ed25519 signature of "yakuza-guest-grant-v1 <authority> <deploy>\n". A
# signature does not expire: revoking a deploy is the host gate's job.
set -euo pipefail
umask 077

# What precedes a 32 byte ed25519 secret in a PKCS#8 key.
pkcs8=302e020100300506032b657004220420

fail() {
  echo "guest-grant: $*" >&2
  exit 2
}

usage() {
  fail "usage: guest-grant.sh public <keypair-file> | sign <keypair-file> <authority> <deploy>"
}

is_id() { [[ "$1" =~ ^[0-9a-f]{64}$ ]]; }

hex_of() { od -An -v -tx1 | tr -d ' \n'; }

bytes_of() {
  local hex="$1" i
  for ((i = 0; i < ${#hex}; i += 2)); do
    printf '%b' "\\x${hex:i:2}"
  done
}

# Writes the key file's secret to "${work}/key.der", and sets `public` to its public key.
read_key() {
  local keyfile="$1" mode hex
  [[ -f "${keyfile}" && ! -L "${keyfile}" && -O "${keyfile}" ]] ||
    fail "the key file must be a regular file of your own"
  mode="$(stat -c %a -- "${keyfile}")" || fail "could not look at the key file"
  (((8#${mode} & 8#077) == 0)) || fail "others can reach the key file: chmod 600 it"
  # A Solana key file is the secret's 32 bytes and then the public key's 32, as JSON numbers.
  hex="$(jq -r 'if type == "array" and length == 64 and
      all(.[]; type == "number" and . >= 0 and . <= 255 and . == floor)
    then .[] else error("not a key") end' "${keyfile}" 2>/dev/null |
    while read -r byte; do printf '%02x' "${byte}"; done)" || hex=
  [[ "${#hex}" == 128 ]] || fail "that is not a Solana key file"
  bytes_of "${pkcs8}${hex:0:64}" >"${work}/key.der"
  public="$(openssl pkey -inform DER -in "${work}/key.der" -pubout -outform DER |
    tail -c 32 | hex_of)" || fail "openssl could not read the key"
  [[ "${public}" == "${hex:64}" ]] || fail "the key file's two halves do not belong together"
}

(($# >= 2)) || usage
command -v jq >/dev/null || fail "jq is not installed"
command -v openssl >/dev/null || fail "openssl is not installed"
work="$(mktemp -d)"
trap 'rm -rf -- "${work}"' EXIT

case "$1" in
  public)
    (($# == 2)) || usage
    read_key "$2"
    echo "${public}"
    ;;
  sign)
    (($# == 4)) || usage
    is_id "$3" || fail "the authority is not 64 lowercase hexadecimal digits"
    is_id "$4" || fail "the deploy is not 64 lowercase hexadecimal digits"
    read_key "$2"
    printf 'yakuza-guest-grant-v1 %s %s\n' "$3" "$4" >"${work}/grant"
    openssl pkeyutl -sign -rawin -keyform DER -inkey "${work}/key.der" \
      -in "${work}/grant" -out "${work}/signature" || fail "openssl could not sign"
    signature="$(hex_of <"${work}/signature")"
    [[ "${#signature}" == 128 ]] || fail "openssl made something else than a signature"
    echo "${signature}"
    ;;
  *) usage ;;
esac
