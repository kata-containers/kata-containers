#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
default_source_repo=$(cd "$script_dir/../../.." && pwd)

usage() {
    cat <<'USAGE'
Usage: build-rpm.sh [PREPARED_DIR]

Without PREPARED_DIR, resolve KATA_SOURCE_REPO (default: this repository) at
KATA_REVISION (default: HEAD), download its locked Git packages, and build an
SRPM. PREPARED_DIR is an optional test/reuse path created by download-deps.sh.
No binary compilation, upload, or target-host operation is performed.
USAGE
}

if [[ ${1:-} == --help || ${1:-} == -h ]]; then
    usage
    exit 0
fi

if [[ $# -gt 0 ]]; then
    prepared_dir=$1
else
    source_repo=${KATA_SOURCE_REPO:-$default_source_repo}
    revision=${KATA_REVISION:-HEAD}
    commit=$(git -C "$source_repo" rev-parse "$revision^{commit}") || {
        printf 'error: cannot resolve %s in %s\n' "$revision" "$source_repo" >&2
        exit 1
    }
    version=$(git -C "$source_repo" show "$commit:VERSION")
    short_commit=$(git -C "$source_repo" rev-parse --short=9 "$commit")
    prepared_dir="$script_dir/dist/$version-$short_commit"
    "$script_dir/download-deps.sh" "$script_dir/dist" "$source_repo" "$revision"
fi

if [[ ! -f $prepared_dir/kata-deps-manifest.txt ]]; then
    printf 'error: %s is not prepared; run download-deps.sh first\n' \
        "$prepared_dir" >&2
    exit 1
fi
prepared_dir=$(cd "$prepared_dir" && pwd)
command -v rpmbuild >/dev/null 2>&1 || {
    printf 'error: rpmbuild is required to create the SRPM\n' >&2
    exit 1
}

manifest_value() {
    sed -n "s/^$1=//p" "$prepared_dir/kata-deps-manifest.txt" | head -n 1
}

version=$(manifest_value source_version)
commit=$(manifest_value source_commit)
short_commit=$(manifest_value source_short_commit)
source_archive=$(manifest_value source_archive)
vendor_archive=$(manifest_value vendor_archive)

[[ $version && $commit && $short_commit && $source_archive && $vendor_archive ]] || {
    printf 'error: incomplete dependency manifest in %s\n' "$prepared_dir" >&2
    exit 1
}

(
    cd "$prepared_dir"
    sha256sum -c SHA256SUMS
)

topdir="$prepared_dir/rpmbuild"
mkdir -p "$topdir"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS,TMP}
for file in "$source_archive" "$vendor_archive" kata-runtime-Cargo.lock \
        gperf-3.3.tar.gz libseccomp-2.6.1.tar.gz \
        kata-runtime-vendor-config.toml kata-agent-vendor-config.toml \
        kata-deps-manifest.txt; do
    ln -f "$prepared_dir/$file" "$topdir/SOURCES/$file"
done
sed \
    -e "s/^%global kata_version .*/%global kata_version $version/" \
    -e "s/^%global kata_commit .*/%global kata_commit $commit/" \
    -e "s/^%global kata_short_commit .*/%global kata_short_commit $short_commit/" \
    "$script_dir/kata-shim-agent.spec" >"$topdir/SPECS/kata-shim-agent.spec"

rpmbuild -bs --target=x86_64 \
    --define "_topdir $topdir" \
    --define "_tmppath $topdir/TMP" \
    "$topdir/SPECS/kata-shim-agent.spec"

srpm=$(find "$topdir/SRPMS" -maxdepth 1 -type f -name '*.src.rpm' -print -quit)
[[ -n $srpm ]] || {
    printf 'error: rpmbuild completed without an SRPM\n' >&2
    exit 1
}
mv -f "$srpm" "$prepared_dir/"

printf '\nSource commit: %s\n' "$commit"
printf 'SRPM: %s/%s\n' "$prepared_dir" "$(basename "$srpm")"
printf 'Upload that file to the x86_64 build host, then run:\n'
printf '  rpmbuild --rebuild %s\n' "$(basename "$srpm")"
printf 'Build requires rust-toolchain.toml and the x86_64-unknown-linux-musl target.\n'
