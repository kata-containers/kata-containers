#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source_repo=${KATA_SOURCE_REPO:-$(cd "$script_dir/../../.." && pwd)}
revision=${KATA_REVISION:-HEAD}
output_dir=${KATA_OUTPUT_DIR:-$script_dir/dist}

aliyun_host=${ALIYUN_HOST:-aliyun.cloud.vm}
aliyun_user=${ALIYUN_USER:-root}
aliyun_workdir=${ALIYUN_WORKDIR:-/root/kata-srpm}
aliyun_native_cache=${ALIYUN_NATIVE_CACHE:-/root/kata-srpm-588c9665b/native}
aliyun_rustup_home=${ALIYUN_RUSTUP_HOME:-/root/kata-srpm-904689b81-20261203/rustup-home}
aliyun_cargo_home=${ALIYUN_CARGO_HOME:-/root/kata-srpm-904689b81-20261203/cargo-home}
aliyun_toolchain_bin=${ALIYUN_TOOLCHAIN_BIN:-$aliyun_rustup_home/toolchains/1.98-x86_64-unknown-linux-gnu/bin}
remote="$aliyun_user@$aliyun_host"

usage() {
    cat <<'USAGE'
Usage: fetch-deps.sh

Analyze the current Kata revision, upload only the Git package list to the
download host, wait for packaging, and download the vendor archive locally.

Environment:
  KATA_SOURCE_REPO   Source repository (default: this repository)
  KATA_REVISION      Revision to build (default: HEAD)
  KATA_OUTPUT_DIR    Prepared artifacts directory (default: packaging/rpm/dist)
  ALIYUN_HOST        Download host/IP (default: aliyun.cloud.vm)
  ALIYUN_USER        SSH user (default: root)
  ALIYUN_WORKDIR     Remote workspace (default: /root/kata-srpm)
  ALIYUN_RUSTUP_HOME Remote rustup home
  ALIYUN_CARGO_HOME  Remote Cargo home
  ALIYUN_TOOLCHAIN_BIN Remote Rust 1.98 bin directory
USAGE
}

if [[ ${1:-} == --help || ${1:-} == -h ]]; then
    usage
    exit 0
fi
if [[ $# -gt 0 ]]; then
    usage >&2
    exit 1
fi

for command in git scp ssh sha256sum curl; do
    command -v "$command" >/dev/null 2>&1 || {
        printf 'error: required command not found: %s\n' "$command" >&2
        exit 1
    }
done

commit=$(git -C "$source_repo" rev-parse "$revision^{commit}")
version=$(git -C "$source_repo" show "$commit:VERSION")
short_commit=$(git -C "$source_repo" rev-parse --short=9 "$commit")
prepared_dir="$output_dir/$version-$short_commit"
vendor_archive="kata-git-vendor-$version-$short_commit.tar.gz"

printf 'Analyzing %s (%s)\n' "$version" "$commit"
"$script_dir/download-deps.sh" metadata "$output_dir" "$source_repo" "$revision"

if [[ -f $prepared_dir/$vendor_archive && -f $prepared_dir/SHA256SUMS ]]; then
    (cd "$prepared_dir" && sha256sum -c SHA256SUMS)
    printf 'Reusing complete local dependency set: %s\n' "$prepared_dir"
    exit 0
fi

remote_prepared="$aliyun_workdir/split/$version-$short_commit"
printf 'Uploading Git package list to %s\n' "$remote"
ssh "$remote" "mkdir -p '$remote_prepared/scripts'"
scp "$script_dir/download-deps.sh" "$remote:$remote_prepared/scripts/download-deps.sh"
scp "$prepared_dir/git-packages.tsv" "$prepared_dir/kata-deps-manifest.txt" \
    "$remote:$remote_prepared/"

printf 'Downloading native build sources on %s\n' "$remote"
ssh "$remote" "set -euo pipefail; cd '$remote_prepared'
if [[ ! -f gperf-3.3.tar.gz && -f '$aliyun_native_cache/gperf-3.3.tar.gz' ]]; then
    cp '$aliyun_native_cache/gperf-3.3.tar.gz' .
fi
if [[ ! -f gperf-3.3.tar.gz ]]; then
    curl -fSL --retry 5 --retry-delay 2 --connect-timeout 20 --max-time 300 \
        -o gperf-3.3.tar.gz https://ftp.gnu.org/gnu/gperf/gperf-3.3.tar.gz
fi
if [[ ! -f libseccomp-2.6.1.tar.gz && -f '$aliyun_native_cache/libseccomp-2.6.1.tar.gz' ]]; then
    cp '$aliyun_native_cache/libseccomp-2.6.1.tar.gz' .
fi
if [[ ! -f libseccomp-2.6.1.tar.gz ]]; then
    curl -fSL --retry 5 --retry-delay 2 --connect-timeout 20 --max-time 300 \
        -o libseccomp-2.6.1.tar.gz \
        https://github.com/seccomp/libseccomp/releases/download/v2.6.1/libseccomp-2.6.1.tar.gz
fi"
scp "$remote:$remote_prepared/gperf-3.3.tar.gz" "$remote:$remote_prepared/libseccomp-2.6.1.tar.gz" "$prepared_dir/"

printf 'Waiting for Git vendor packaging on %s\n' "$remote"
ssh "$remote" "set -euo pipefail
export RUSTUP_HOME='$aliyun_rustup_home'
export CARGO_HOME='$aliyun_cargo_home'
export PATH='$aliyun_toolchain_bin:/usr/local/bin:/usr/bin:/bin'
export CARGO_SOURCE_CRATES_IO_REPLACE_WITH=rsproxy-sparse
export CARGO_SOURCE_RSPROXY_SPARSE_REGISTRY='sparse+https://rsproxy.cn/index/'
bash '$remote_prepared/scripts/download-deps.sh' vendor '$remote_prepared'"

scp "$remote:$remote_prepared/$vendor_archive" "$prepared_dir/"
"$script_dir/download-deps.sh" finalize "$prepared_dir"
printf 'Dependencies ready: %s\n' "$prepared_dir"
printf 'Next: %s/build-srpm.sh %s\n' "$script_dir" "$prepared_dir"
