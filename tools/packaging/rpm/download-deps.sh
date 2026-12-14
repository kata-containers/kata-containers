#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
default_source_repo=$(cd "$script_dir/../../.." && pwd)

usage() {
    cat <<'USAGE'
Usage:
  download-deps.sh [OUTPUT_DIR] [SOURCE_REPO] [REVISION]
  download-deps.sh metadata [OUTPUT_DIR] [SOURCE_REPO] [REVISION]
  download-deps.sh vendor [PREPARED_DIR]
  download-deps.sh finalize [PREPARED_DIR]

metadata runs locally and emits source, configs, and git-packages.tsv.
vendor runs on the download host and uses only git-packages.tsv.
finalize runs locally after downloading the vendor archive and writes SHA256SUMS.
With no mode, the full metadata+vendor+finalize flow runs on one host.
USAGE
}

if [[ ${1:-} == --help || ${1:-} == -h ]]; then
    usage
    exit 0
fi

mode=all
if [[ ${1:-} == metadata || ${1:-} == vendor || ${1:-} == finalize ]]; then
    mode=$1
    shift
fi

if [[ $mode == finalize ]]; then
    prepared_dir=${1:?PREPARED_DIR is required}
    vendor_archive=$(sed -n 's/^vendor_archive=//p' "$prepared_dir/kata-deps-manifest.txt")
    source_archive=$(sed -n 's/^source_archive=//p' "$prepared_dir/kata-deps-manifest.txt")
    [[ -f $prepared_dir/$vendor_archive ]]
    (
        cd "$prepared_dir"
        sha256sum "$source_archive" "$vendor_archive" kata-runtime-Cargo.lock \
            gperf-3.3.tar.gz libseccomp-2.6.1.tar.gz \
            kata-runtime-vendor-config.toml kata-agent-vendor-config.toml \
            kata-deps-manifest.txt >SHA256SUMS
        sha256sum -c SHA256SUMS
    )
    exit 0
fi

if [[ $mode == vendor ]]; then
    prepared_dir=${1:?PREPARED_DIR is required}
    vendor_archive=$(sed -n 's/^vendor_archive=//p' "$prepared_dir/kata-deps-manifest.txt")
    [[ -f $prepared_dir/git-packages.tsv && -n $vendor_archive ]]
    workdir=$(mktemp -d "$prepared_dir/.vendor.XXXXXX")
    trap 'rm -rf -- "$workdir"' EXIT
else
    output_dir=${1:-$script_dir/dist}
    source_repo=${2:-$default_source_repo}
    revision=${3:-HEAD}
fi
if [[ $mode != vendor ]]; then
    mkdir -p "$output_dir"
    output_dir=$(cd "$output_dir" && pwd)
fi

for command in git cargo python3 tar gzip sha256sum; do
    command -v "$command" >/dev/null 2>&1 || {
        printf 'error: required command not found: %s\n' "$command" >&2
        exit 1
    }
done

package_git_dependency() {
    local name=$1 package_version=$2 manifest_path=$3 target_directory=$4
    printf 'Packaging Git dependency %s %s\n' "$name" "$package_version"
    standalone="$workdir/standalone/$name"
    python3 - "$(dirname "$manifest_path")" "$standalone" <<'PYCOPY'
from pathlib import Path
import shutil
import sys
shutil.copytree(
    Path(sys.argv[1]),
    Path(sys.argv[2]),
    ignore=shutil.ignore_patterns('.git', 'target'),
)
PYCOPY
    if ! grep -q '^\[workspace\]$' "$standalone/Cargo.toml"; then
        printf '\n[workspace]\n' >>"$standalone/Cargo.toml"
    fi
    if cargo package --offline --allow-dirty --no-verify \
            --manifest-path "$standalone/Cargo.toml"; then
        package_archive="$standalone/target/package/$name-$package_version.crate"
    else
        cargo package --allow-dirty --no-verify --manifest-path "$manifest_path"
        package_root=$(git -C "$(dirname "$manifest_path")" rev-parse --show-toplevel)
        package_archive=$(find "$package_root" \
            -path "*/target/package/$name-$package_version.crate" -print -quit)
    fi
    [[ -n $package_archive && -f $package_archive ]] || {
        printf 'error: cargo package did not create %s\n' "$package_archive" >&2
        return 1
    }
    [[ ! -e $workdir/vendor/git/$name ]] || {
        printf 'error: duplicate Git package destination: %s\n' "$name" >&2
        return 1
    }
    mkdir -p "$workdir/package/$name"
    tar -xzf "$package_archive" -C "$workdir/package/$name"
    package_root=$(git -C "$(dirname "$manifest_path")" rev-parse --show-toplevel)
    if [[ $name == pcilibs-rs ]]; then
        python3 - "$package_root/pciids" "$workdir/vendor/git/$name/pciids" <<'PYPCIIDS'
from pathlib import Path
import shutil
try:
    from distutils.dir_util import copy_tree
except ImportError:
    def copy_tree(src, dst):
        shutil.copytree(src, dst, dirs_exist_ok=True)
import sys
copy_tree(
    str(Path(sys.argv[1])),
    str(Path(sys.argv[2])),
)
PYPCIIDS
    fi
    python3 - "$workdir/package/$name/$name-$package_version" \
        "$workdir/vendor/git/$name" <<'PYVENDOR'
from pathlib import Path
import shutil
try:
    from distutils.dir_util import copy_tree
except ImportError:
    def copy_tree(src, dst):
        shutil.copytree(src, dst, dirs_exist_ok=True)
import hashlib
import json
import sys

source = Path(sys.argv[1])
destination = Path(sys.argv[2])
copy_tree(str(source), str(destination))
files = {}
for path in sorted(destination.rglob('*')):
    if path.is_file():
        relative = path.relative_to(destination).as_posix()
        files[relative] = hashlib.sha256(path.read_bytes()).hexdigest()
(destination / '.cargo-checksum.json').write_text(
    json.dumps({'files': files, 'package': None}, separators=(',', ':'), sort_keys=True)
)
PYVENDOR
}

ensure_git_checkout() {
    local repo_url=$1 git_commit=$2 key repo
    key=$(printf '%s' "$repo_url@$git_commit" | sha256sum | awk '{print $1}')
    repo="$workdir/git-src/$key"
    if [[ ! -d $repo/.git ]]; then
        git init -q "$repo"
        git -C "$repo" remote add origin "$repo_url"
        for attempt in 1 2 3 4 5; do
            if git -C "$repo" fetch --depth 1 origin "$git_commit"; then
                break
            fi
            [[ $attempt -lt 5 ]] || return 1
            sleep 2
        done
        git -C "$repo" checkout -q --detach FETCH_HEAD
        for attempt in 1 2 3 4 5; do
            if git -C "$repo" submodule update --init --recursive >&2; then
                break
            fi
            [[ $attempt -lt 5 ]] || return 1
            sleep 2
        done
    fi
    [[ $(git -C "$repo" rev-parse HEAD) == "$git_commit" ]]
    printf '%s\n' "$repo"
}

if [[ $mode == vendor ]]; then
    while IFS=$'\t' read -r name package_version repo_url git_commit package_path source; do
        repo=$(ensure_git_checkout "$repo_url" "$git_commit")
        package_git_dependency "$name" "$package_version" \
            "$repo/$package_path/Cargo.toml" "$repo/target"
    done <"$prepared_dir/git-packages.tsv"
    tar -cf - -C "$workdir" vendor | gzip -n -9 >"$prepared_dir/$vendor_archive"
    printf 'Vendor archive: %s\n' "$prepared_dir/$vendor_archive"
    exit 0
fi

commit=$(git -C "$source_repo" rev-parse "$revision^{commit}") || {
    printf 'error: Kata revision %s is unavailable in %s\n' \
        "$revision" "$source_repo" >&2
    exit 1
}
[[ $commit =~ ^[0-9a-f]{40}$ ]] || {
    printf 'error: resolved commit is invalid: %s\n' "$commit" >&2
    exit 1
}
version=$(git -C "$source_repo" show "$commit:VERSION")
short_commit=$(git -C "$source_repo" rev-parse --short=9 "$commit")
source_name="kata-containers-$version-$short_commit"
source_archive="$source_name.tar.gz"
vendor_archive="kata-git-vendor-$version-$short_commit.tar.gz"
prepared_dir="$output_dir/$version-$short_commit"
vendor_format=cargo-package-v3

if [[ -f $prepared_dir/SHA256SUMS && -f $prepared_dir/kata-deps-manifest.txt ]] \
        && grep -q "^source_commit=$commit$" "$prepared_dir/kata-deps-manifest.txt" \
        && grep -q "^vendor_archive=$vendor_archive$" "$prepared_dir/kata-deps-manifest.txt" \
        && grep -q "^vendor_format=$vendor_format$" "$prepared_dir/kata-deps-manifest.txt"; then
    if (cd "$prepared_dir" && sha256sum -c SHA256SUMS); then
        printf 'Reusing verified Git dependencies: %s\n' "$prepared_dir"
        exit 0
    fi
fi

workdir=$(mktemp -d "$output_dir/.kata-git-deps.XXXXXX")
trap 'rm -rf -- "$workdir"' EXIT

printf 'Exporting Kata %s (%s)\n' "$version" "$commit"
git -C "$source_repo" archive --format=tar --prefix="$source_name/" \
    --output="$workdir/source.tar" "$commit"
gzip -n -9 -c "$workdir/source.tar" >"$workdir/$source_archive"
mkdir "$workdir/source"
tar -xf "$workdir/source.tar" -C "$workdir/source"
source_dir="$workdir/source/$source_name"
cp "$source_dir/Cargo.lock" "$workdir/Cargo.lock.upstream"

# Older snapshot branches added a local cgroups-rs 0.5.0 patch without this
# lockfile update. Newer revisions, including ones already fixed, pass through.
python3 - "$source_dir/Cargo.lock" <<'PYLOCK'
from pathlib import Path
import sys

path = Path(sys.argv[1])
content = path.read_text()
old = '''name = "cgroups-rs"
version = "0.5.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "efc46cf39fc5922b840030e0e5b378ce5caa9a824a675a95c6dec2c2c9ce9468"
dependencies = ['''
new = '''name = "cgroups-rs"
version = "0.5.0"
dependencies = ['''
if old in content:
    if content.count(old) != 1:
        raise SystemExit('error: ambiguous legacy cgroups-rs lock entry')
    path.write_text(content.replace(old, new))
PYLOCK
cp "$source_dir/Cargo.lock" "$workdir/kata-runtime-Cargo.lock"
runtime_lock_sha256=$(sha256sum "$workdir/Cargo.lock.upstream" | awk '{print $1}')
runtime_vendor_lock_sha256=$(sha256sum "$source_dir/Cargo.lock" | awk '{print $1}')
if git -C "$source_repo" cat-file -e "$commit:src/agent/Cargo.lock" 2>/dev/null; then
    agent_lock_sha256=$(sha256sum "$source_dir/src/agent/Cargo.lock" | awk '{print $1}')
else
    agent_lock_sha256=shared-root-lock
fi

# Source commits are allowed to change without invalidating unchanged Git
# dependencies. Only lockfile content and vendor format determine this cache.
for cached_manifest in "$output_dir"/*/kata-deps-manifest.txt; do
    [[ -f $cached_manifest ]] || continue
    [[ $cached_manifest == "$prepared_dir/kata-deps-manifest.txt" ]] && continue
    cached_dir=$(dirname "$cached_manifest")
    grep -q "^runtime_lock_sha256=$runtime_lock_sha256$" "$cached_manifest" || continue
    grep -q "^agent_lock_sha256=$agent_lock_sha256$" "$cached_manifest" || continue
    grep -q "^vendor_format=$vendor_format$" "$cached_manifest" || continue
    cached_vendor_archive=$(sed -n 's/^vendor_archive=//p' "$cached_manifest")
    [[ -f $cached_dir/$cached_vendor_archive ]] || continue
    if (cd "$cached_dir" && sha256sum -c SHA256SUMS >/dev/null); then
        printf 'Reusing verified lockfile dependencies from %s\n' "$cached_dir"
        mkdir -p "$prepared_dir"
        cp "$workdir/$source_archive" "$prepared_dir/$source_archive"
        cp "$workdir/kata-runtime-Cargo.lock" "$prepared_dir/kata-runtime-Cargo.lock"
        cp "$cached_dir/gperf-3.3.tar.gz" "$cached_dir/libseccomp-2.6.1.tar.gz" "$prepared_dir/"
        ln -f "$cached_dir/$cached_vendor_archive" "$prepared_dir/$vendor_archive"
        cp "$cached_dir/kata-runtime-vendor-config.toml" "$prepared_dir/"
        cp "$cached_dir/kata-agent-vendor-config.toml" "$prepared_dir/"
        {
            printf 'source_version=%s\n' "$version"
            printf 'source_commit=%s\n' "$commit"
            printf 'source_short_commit=%s\n' "$short_commit"
            printf 'source_archive=%s\n' "$source_archive"
            printf 'vendor_archive=%s\n' "$vendor_archive"
            printf 'runtime_lock_sha256=%s\n' "$runtime_lock_sha256"
            printf 'runtime_vendor_lock_sha256=%s\n' "$runtime_vendor_lock_sha256"
            printf 'agent_lock_sha256=%s\n' "$agent_lock_sha256"
            printf 'cargo_version=%s\n' "$(cargo --version)"
            printf 'target_arch=x86_64\n'
            printf 'target_triple=x86_64-unknown-linux-musl\n'
            printf 'registry_source=build-environment\n'
            printf 'vendor_format=%s\n' "$vendor_format"
            grep -E '^(runtime|agent)_git_dependency=' "$cached_manifest" || true
        } >"$prepared_dir/kata-deps-manifest.txt"
        (
            cd "$prepared_dir"
            sha256sum "$source_archive" "$vendor_archive" kata-runtime-Cargo.lock \
                gperf-3.3.tar.gz libseccomp-2.6.1.tar.gz \
                kata-runtime-vendor-config.toml kata-agent-vendor-config.toml \
                kata-deps-manifest.txt >SHA256SUMS
            sha256sum -c SHA256SUMS
        )
        printf 'Prepared new source with cached Git dependencies: %s\n' "$prepared_dir"
        exit 0
    fi
done

export CARGO_NET_GIT_FETCH_WITH_CLI=true

printf 'Resolving runtime Git packages with Cargo metadata\n'
(
    cd "$source_dir"
    cargo metadata --all-features --locked --format-version 1 --manifest-path Cargo.toml \
        >"$workdir/runtime-metadata.json"
)

if git -C "$source_repo" cat-file -e "$commit:src/agent/Cargo.lock" 2>/dev/null; then
    printf 'Resolving split agent workspace Git packages\n'
    (
        cd "$source_dir/src/agent"
        cargo metadata --all-features --locked --format-version 1 --manifest-path Cargo.toml \
            >"$workdir/agent-metadata.json"
    )
else
    cp "$workdir/runtime-metadata.json" "$workdir/agent-metadata.json"
fi

python3 - "$workdir" <<'PYCONFIG'
from pathlib import Path
from urllib.parse import parse_qsl, urlsplit
import json
import subprocess
import sys

workdir = Path(sys.argv[1])
packages = {}
for component in ('runtime', 'agent'):
    metadata = json.loads((workdir / f'{component}-metadata.json').read_text())
    sources = {}
    for package in metadata['packages']:
        source = package.get('source')
        if not source or not source.startswith('git+'):
            continue
        key = (package['name'], package['version'], package['manifest_path'])
        packages[key] = {
            'name': package['name'],
            'version': package['version'],
            'manifest_path': package['manifest_path'],
            'target_directory': metadata['target_directory'],
            'source': source,
        }
        sources[source.split('#', 1)[0]] = source
    lines = []
    for source_id, source in sorted(sources.items()):
        without_prefix = source_id[4:]
        repo_url = without_prefix.split('?', 1)[0]
        query = urlsplit(without_prefix).query
        lines.extend([
            f'[source."{source_id}"]',
            f'git = "{repo_url}"',
        ])
        for key, value in parse_qsl(query):
            lines.append(f'{key} = "{value}"')
        lines.append('replace-with = "kata-git-vendor"\n')
    lines.extend([
        '[source.kata-git-vendor]',
        'directory = "@VENDOR_DIR@"',
        '',
    ])
    (workdir / f'kata-{component}-vendor-config.toml').write_text('\n'.join(lines))
    with (workdir / f'{component}-git-sources.txt').open('w') as output:
        for source in sorted(set(sources.values())):
            output.write(f'{component}_git_dependency={source}\n')

with (workdir / 'packages.tsv').open('w') as output:
    for package in sorted(packages.values(), key=lambda item: (item['name'], item['version'])):
        output.write('\t'.join([
            package['name'], package['version'], package['manifest_path'],
            package['target_directory'], package['source'],
        ]) + '\n')

with (workdir / 'git-packages.tsv').open('w') as output:
    for package in sorted(packages.values(), key=lambda item: (item['name'], item['version'])):
        manifest_dir = Path(package['manifest_path']).parent
        repo_root = Path(subprocess.check_output([
            'git', '-C', str(manifest_dir), 'rev-parse', '--show-toplevel'
        ], text=True).strip())
        package_path = manifest_dir.relative_to(repo_root).as_posix()
        source = package['source']
        repo_url = source[4:].split('?', 1)[0].split('#', 1)[0]
        git_commit = source.rsplit('#', 1)[1]
        output.write('\t'.join([
            package['name'], package['version'], repo_url, git_commit,
            package_path, source,
        ]) + '\n')
PYCONFIG

if [[ $mode == metadata ]]; then
    mkdir -p "$prepared_dir"
    for file in "$source_archive" kata-runtime-Cargo.lock \
            kata-runtime-vendor-config.toml kata-agent-vendor-config.toml; do
        mv -f "$workdir/$file" "$prepared_dir/$file"
    done
    mv -f "$workdir/packages.tsv" "$workdir/git-packages.tsv" "$prepared_dir/"
    {
        printf 'source_version=%s\n' "$version"
        printf 'source_commit=%s\n' "$commit"
        printf 'source_short_commit=%s\n' "$short_commit"
        printf 'source_archive=%s\n' "$source_archive"
        printf 'vendor_archive=%s\n' "$vendor_archive"
        printf 'runtime_lock_sha256=%s\n' "$runtime_lock_sha256"
        printf 'runtime_vendor_lock_sha256=%s\n' "$runtime_vendor_lock_sha256"
        printf 'agent_lock_sha256=%s\n' "$agent_lock_sha256"
        printf 'cargo_version=%s\n' "$(cargo --version)"
        printf 'target_arch=x86_64\n'
        printf 'target_triple=x86_64-unknown-linux-musl\n'
        printf 'registry_source=build-environment\n'
        printf 'vendor_format=%s\n' "$vendor_format"
        cat "$workdir/runtime-git-sources.txt" "$workdir/agent-git-sources.txt"
    } >"$prepared_dir/kata-deps-manifest.txt"
    printf 'Git package list: %s\n' "$prepared_dir/git-packages.tsv"
    printf 'Run vendor on the download host, download the vendor archive, then run finalize.\n'
    exit 0
fi

while IFS=$'\t' read -r name package_version manifest_path target_directory source; do
    package_git_dependency "$name" "$package_version" "$manifest_path" "$target_directory"
done <"$workdir/packages.tsv"

tar -cf - -C "$workdir" vendor | gzip -n -9 >"$workdir/$vendor_archive"
{
    printf 'source_version=%s\n' "$version"
    printf 'source_commit=%s\n' "$commit"
    printf 'source_short_commit=%s\n' "$short_commit"
    printf 'source_archive=%s\n' "$source_archive"
    printf 'vendor_archive=%s\n' "$vendor_archive"
    printf 'runtime_lock_sha256=%s\n' "$runtime_lock_sha256"
    printf 'runtime_vendor_lock_sha256=%s\n' "$runtime_vendor_lock_sha256"
    printf 'agent_lock_sha256=%s\n' "$agent_lock_sha256"
    printf 'cargo_version=%s\n' "$(cargo --version)"
    printf 'target_arch=x86_64\n'
    printf 'target_triple=x86_64-unknown-linux-musl\n'
    printf 'registry_source=build-environment\n'
    printf 'vendor_format=%s\n' "$vendor_format"
    cat "$workdir/runtime-git-sources.txt" "$workdir/agent-git-sources.txt"
} >"$workdir/kata-deps-manifest.txt"

mkdir -p "$prepared_dir"
for file in "$source_archive" "$vendor_archive" \
        kata-runtime-Cargo.lock kata-deps-manifest.txt \
        kata-runtime-vendor-config.toml kata-agent-vendor-config.toml; do
    mv -f "$workdir/$file" "$prepared_dir/$file"
done

(
    cd "$prepared_dir"
    sha256sum "$source_archive" "$vendor_archive" kata-runtime-Cargo.lock \
        gperf-3.3.tar.gz libseccomp-2.6.1.tar.gz \
        kata-runtime-vendor-config.toml kata-agent-vendor-config.toml \
        kata-deps-manifest.txt >SHA256SUMS
    sha256sum -c SHA256SUMS
)

printf '\nPrepared source and Git dependencies: %s\n' "$prepared_dir"
printf 'Source commit: %s\n' "$commit"
