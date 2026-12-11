#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT

fail() {
    printf 'FAIL: %s\n' "$1" >&2
    exit 1
}

"$root/download-deps.sh" --help >"$tmp/download-help" 2>&1 \
    || fail 'download-deps.sh --help exits successfully'
"$root/fetch-deps.sh" --help >"$tmp/fetch-help" 2>&1 \
    || fail 'fetch-deps.sh --help exits successfully'
grep -q 'ALIYUN_HOST' "$tmp/fetch-help" \
    || fail 'fetch-deps.sh documents a custom Aliyun host/IP'
"$root/build-srpm.sh" --help >"$tmp/build-srpm-help" 2>&1 \
    || fail 'build-srpm.sh --help exits successfully'
grep -q 'OUTPUT_DIR' "$tmp/download-help" \
    || fail 'download help documents the output directory'

"$root/build-rpm.sh" --help >"$tmp/build-help" 2>&1 \
    || fail 'build-rpm.sh --help exits successfully'
grep -q 'KATA_REVISION' "$tmp/build-help" \
    || fail 'build help documents the prepared directory'

mkdir "$tmp/empty"
if "$root/build-rpm.sh" "$tmp/empty" >"$tmp/missing" 2>&1; then
    fail 'build-rpm.sh rejects an unprepared directory'
fi
grep -q 'download-deps.sh' "$tmp/missing" \
    || fail 'an unprepared directory points to download-deps.sh'

if "$root/download-deps.sh" "$tmp/out" /definitely/not/a/kata/repository \
        >"$tmp/bad-source" 2>&1; then
    fail 'download-deps.sh rejects an invalid source repository'
fi

# A new source commit with identical lockfiles must reuse the existing Git
# vendor without invoking Cargo metadata or downloading Git repositories.
reuse_repo="$tmp/reuse-repo"
git init -q "$reuse_repo"
git -C "$reuse_repo" config user.name Test
git -C "$reuse_repo" config user.email test@example.com
printf '4.4.0\n' >"$reuse_repo/VERSION"
printf 'version = 4\n' >"$reuse_repo/Cargo.lock"
printf '[package]\nname = "cache-test"\nversion = "0.1.0"\n' >"$reuse_repo/Cargo.toml"
git -C "$reuse_repo" add VERSION Cargo.lock Cargo.toml
git -C "$reuse_repo" commit -qm 'new source commit'
new_commit=$(git -C "$reuse_repo" rev-parse HEAD)
lock_hash=$(sha256sum "$reuse_repo/Cargo.lock" | awk '{print $1}')
old_dir="$tmp/reuse-dist/1.0.0-oldcommit"
mkdir -p "$old_dir"
printf 'shared git vendor\n' >"$old_dir/kata-git-vendor-1.0.0-oldcommit.tar.gz"
printf 'old source\n' >"$old_dir/kata-containers-1.0.0-oldcommit.tar.gz"
printf 'native source\n' >"$old_dir/gperf-3.3.tar.gz"
printf 'native source\n' >"$old_dir/libseccomp-2.6.1.tar.gz"
cp "$reuse_repo/Cargo.lock" "$old_dir/kata-runtime-Cargo.lock"
printf 'directory = "@VENDOR_DIR@"\n' >"$old_dir/kata-runtime-vendor-config.toml"
printf 'directory = "@VENDOR_DIR@"\n' >"$old_dir/kata-agent-vendor-config.toml"
cat >"$old_dir/kata-deps-manifest.txt" <<MANIFEST
source_version=1.0.0
source_commit=0000000000000000000000000000000000000001
source_short_commit=oldcommit
source_archive=kata-containers-1.0.0-oldcommit.tar.gz
vendor_archive=kata-git-vendor-1.0.0-oldcommit.tar.gz
runtime_lock_sha256=$lock_hash
runtime_vendor_lock_sha256=$lock_hash
agent_lock_sha256=shared-root-lock
target_arch=x86_64
target_triple=x86_64-unknown-linux-musl
registry_source=build-environment
vendor_format=cargo-package-v3
MANIFEST
(
    cd "$old_dir"
    sha256sum kata-containers-1.0.0-oldcommit.tar.gz \
        kata-git-vendor-1.0.0-oldcommit.tar.gz kata-runtime-Cargo.lock \
        kata-runtime-vendor-config.toml kata-agent-vendor-config.toml \
        kata-deps-manifest.txt >SHA256SUMS
)
"$root/download-deps.sh" "$tmp/reuse-dist" "$reuse_repo" HEAD \
    >"$tmp/reuse-output" 2>&1 \
    || { cat "$tmp/reuse-output" >&2; fail 'identical lockfiles reuse the existing Git vendor'; }
new_short=$(git -C "$reuse_repo" rev-parse --short=9 HEAD)
new_dir="$tmp/reuse-dist/4.4.0-$new_short"
grep -q "^source_commit=$new_commit$" "$new_dir/kata-deps-manifest.txt" \
    || fail 'the new manifest records the new source commit'
test "$(cat "$new_dir/kata-git-vendor-4.4.0-$new_short.tar.gz")" = 'shared git vendor' \
    || fail 'the cached Git vendor is reused with the new source version name'
grep -q 'Reusing verified lockfile dependencies' "$tmp/reuse-output" \
    || fail 'cache reuse is reported explicitly'

# The vendor stage consumes only a small Git package list generated on another host.
vendor_repo="$tmp/vendor-repo"
git init -q "$vendor_repo"
git -C "$vendor_repo" config user.name Test
git -C "$vendor_repo" config user.email test@example.com
mkdir -p "$vendor_repo/src"
printf '[package]\nname = "cache-test"\nversion = "0.1.0"\nedition = "2021"\n' >"$vendor_repo/Cargo.toml"
printf 'pub fn answer() -> u8 { 42 }\n' >"$vendor_repo/src/lib.rs"
git -C "$vendor_repo" add Cargo.toml src/lib.rs
git -C "$vendor_repo" commit -qm 'vendor fixture'
vendor_commit=$(git -C "$vendor_repo" rev-parse HEAD)
vendor_prepared="$tmp/vendor-prepared"
mkdir -p "$vendor_prepared"
printf 'source\n' >"$vendor_prepared/kata-containers-1.0.0-testcommit.tar.gz"
printf 'version = 4\n' >"$vendor_prepared/kata-runtime-Cargo.lock"
printf 'native source\n' >"$vendor_prepared/gperf-3.3.tar.gz"
printf 'native source\n' >"$vendor_prepared/libseccomp-2.6.1.tar.gz"
printf 'directory = "@VENDOR_DIR@"\n' >"$vendor_prepared/kata-runtime-vendor-config.toml"
printf 'directory = "@VENDOR_DIR@"\n' >"$vendor_prepared/kata-agent-vendor-config.toml"
cat >"$vendor_prepared/kata-deps-manifest.txt" <<MANIFEST
source_version=1.0.0
source_commit=$vendor_commit
source_short_commit=testcommit
source_archive=kata-containers-1.0.0-testcommit.tar.gz
vendor_archive=kata-git-vendor-1.0.0-testcommit.tar.gz
runtime_lock_sha256=test
runtime_vendor_lock_sha256=test
agent_lock_sha256=shared-root-lock
target_arch=x86_64
target_triple=x86_64-unknown-linux-musl
registry_source=build-environment
vendor_format=cargo-package-v3
MANIFEST
printf 'cache-test\t0.1.0\tfile://%s\t%s\t.\tgit+file://%s?rev=%s#%s\n' \
    "$vendor_repo" "$vendor_commit" "$vendor_repo" "$vendor_commit" "$vendor_commit" \
    >"$vendor_prepared/git-packages.tsv"
"$root/download-deps.sh" vendor "$vendor_prepared" >"$tmp/vendor-stage" 2>&1 \
    || { cat "$tmp/vendor-stage" >&2; fail 'vendor stage downloads packages from git-packages.tsv'; }
tar -tzf "$vendor_prepared/kata-git-vendor-1.0.0-testcommit.tar.gz" \
    | grep -qx 'vendor/git/cache-test/.cargo-checksum.json' \
    || fail 'vendor stage produces the expected package and checksum'
"$root/download-deps.sh" finalize "$vendor_prepared" >"$tmp/finalize-stage" 2>&1 \
    || { cat "$tmp/finalize-stage" >&2; fail 'finalize stage writes SHA256SUMS locally'; }
(cd "$vendor_prepared" && sha256sum -c SHA256SUMS) >/dev/null \
    || fail 'finalized package checksums are valid'

fake="$tmp/prepared"
mkdir "$fake"
cat >"$fake/kata-deps-manifest.txt" <<'MANIFEST'
source_version=4.4.0
source_commit=588c9665bdd20dc38c199cbb38e86e7df6148909
source_short_commit=588c9665b
source_archive=kata-containers-4.4.0-588c9665b.tar.gz
vendor_archive=kata-git-vendor-4.4.0-588c9665b.tar.gz
MANIFEST
mkdir -p "$tmp/archive/kata-containers-4.4.0-588c9665b/src/runtime-rs" \
    "$tmp/archive/kata-containers-4.4.0-588c9665b/src/agent/.cargo"
printf 'source fixture\n' >"$tmp/archive/kata-containers-4.4.0-588c9665b/src/runtime-rs/Cargo.toml"
printf 'license fixture\n' >"$tmp/archive/kata-containers-4.4.0-588c9665b/LICENSE"
printf 'target linker marker\n' >"$tmp/archive/kata-containers-4.4.0-588c9665b/src/agent/.cargo/config.toml"
tar -czf "$fake/kata-containers-4.4.0-588c9665b.tar.gz" \
    -C "$tmp/archive" kata-containers-4.4.0-588c9665b
mkdir -p "$tmp/archive/vendor/git/api_client" \
    "$tmp/archive/vendor/git/cgroups-rs" \
    "$tmp/archive/vendor/git/s390_pv_core"
tar -czf "$fake/kata-git-vendor-4.4.0-588c9665b.tar.gz" \
    -C "$tmp/archive" vendor
printf 'corrected lock fixture\n' >"$fake/kata-runtime-Cargo.lock"
for native_pkg in gperf-3.3 libseccomp-2.6.1; do
    mkdir -p "$tmp/archive/$native_pkg"
    printf '#!/usr/bin/env bash\nexit 0\n' >"$tmp/archive/$native_pkg/configure"
    chmod +x "$tmp/archive/$native_pkg/configure"
    tar -czf "$fake/$native_pkg.tar.gz" -C "$tmp/archive" "$native_pkg"
done
cat >"$fake/kata-runtime-vendor-config.toml" <<'CONFIG'
[source."git+https://github.com/cloud-hypervisor/cloud-hypervisor?tag=v27.0"]
git = "https://github.com/cloud-hypervisor/cloud-hypervisor"
tag = "v27.0"
replace-with = "kata-git-vendor"
[source.kata-git-vendor]
directory = "@VENDOR_DIR@"
CONFIG
cat >"$fake/kata-agent-vendor-config.toml" <<'CONFIG'
[source."git+https://github.com/ibm-s390-linux/s390-tools?rev=4942504a9a2977d49989a5e5b7c1c8e07dc0fa41"]
git = "https://github.com/ibm-s390-linux/s390-tools"
rev = "4942504a9a2977d49989a5e5b7c1c8e07dc0fa41"
replace-with = "kata-git-vendor"
[source.kata-git-vendor]
directory = "@VENDOR_DIR@"
CONFIG
(
    cd "$fake"
    sha256sum kata-containers-4.4.0-588c9665b.tar.gz \
        kata-git-vendor-4.4.0-588c9665b.tar.gz kata-runtime-Cargo.lock \
        gperf-3.3.tar.gz libseccomp-2.6.1.tar.gz \
        kata-runtime-vendor-config.toml kata-agent-vendor-config.toml \
        kata-deps-manifest.txt >SHA256SUMS
)
"$root/build-rpm.sh" "$fake" >"$tmp/srpm-build" 2>&1 \
    || { cat "$tmp/srpm-build" >&2; fail 'build-rpm.sh creates an SRPM from valid prepared inputs'; }
srpm=$(find "$fake" -maxdepth 1 -type f -name '*.src.rpm' -print -quit)
[[ -n $srpm ]] || fail 'the SRPM is copied to the prepared directory'
rpm -qpl "$srpm" >"$tmp/srpm-contents" \
    || fail 'the generated SRPM is readable by rpm'
test "$(rpm -qp --queryformat '%{ARCH}' "$srpm")" = x86_64 \
    || fail 'the SRPM is explicitly tagged for x86_64'
grep -q 'kata-containers-4.4.0-588c9665b.tar.gz' "$tmp/srpm-contents" \
    || fail 'the SRPM contains the Kata source archive'
grep -q 'kata-git-vendor-4.4.0-588c9665b.tar.gz' "$tmp/srpm-contents" \
    || fail 'the SRPM contains the Git vendor archive'
grep -q 'kata-runtime-Cargo.lock' "$tmp/srpm-contents" \
    || fail 'the SRPM contains the corrected runtime Cargo.lock'
grep -q 'gperf-3.3.tar.gz' "$tmp/srpm-contents" \
    || fail 'the SRPM contains the gperf source'
grep -q 'libseccomp-2.6.1.tar.gz' "$tmp/srpm-contents" \
    || fail 'the SRPM contains the libseccomp source'

rpmbuild -bp --nodeps --target=x86_64 \
    --define "_topdir $fake/rpmbuild" \
    --define "_tmppath $fake/rpmbuild/TMP" \
    "$fake/rpmbuild/SPECS/kata-shim-agent.spec" >"$tmp/rpm-prep" 2>&1 \
    || { cat "$tmp/rpm-prep" >&2; fail 'the SRPM prep stage accepts local sources'; }
prepared_source=$(find "$fake/rpmbuild/BUILD" -type d -name kata-containers-4.4.0-588c9665b -print -quit)
test -f "$prepared_source/src/runtime-rs/Cargo.toml" \
    || fail 'the prep stage does not nest the source directory twice'
test -d "$prepared_source/vendor/git/api_client" \
    || fail 'the prep stage unpacks the Cloud Hypervisor Git dependency'
test -d "$prepared_source/vendor/git/cgroups-rs" \
    || fail 'the prep stage unpacks the cgroups-rs Git dependency'
test -d "$prepared_source/vendor/git/s390_pv_core" \
    || fail 'the prep stage unpacks the s390-tools Git dependency'
grep -q 'directory = ".*/vendor/git"' "$prepared_source/.cargo/config.toml" \
    || fail 'runtime-rs uses the project-level Git vendor config'
grep -q 'directory = ".*/vendor/git"' "$prepared_source/src/agent/.cargo/config.toml" \
    || fail 'agent uses its project-level Git vendor config'
grep -q 'target linker marker' "$prepared_source/src/agent/.cargo/config.toml" \
    || fail 'agent vendor config preserves existing target settings'
if grep -q 'source.crates-io' "$prepared_source/.cargo/config.toml" \
        "$prepared_source/src/agent/.cargo/config.toml"; then
    fail 'project configs leave crates.io to the build environment'
fi

fake_bin="$tmp/fake-bin"
mkdir -p "$fake_bin"
cat >"$fake_bin/make" <<FAKE_MAKE
#!/usr/bin/env bash
case "\$*" in
    *src/runtime-rs*|*src/agent*)
        printf 'offline=%s cargo_home=%s tmpdir=%s libseccomp=%s flags=%s\n' "\$CARGO_NET_OFFLINE" "\${CARGO_HOME:-}" "\$TMPDIR" "\${LIBSECCOMP_LIB_PATH:-}" "\$*" >>"$tmp/fake-build.log"
        ;;
esac
FAKE_MAKE
cat >"$fake_bin/rustc" <<'FAKE_RUSTC'
#!/usr/bin/env bash
if [[ "$1 $2" == "--print sysroot" ]]; then
    printf '%s
' "$FAKE_RUST_SYSROOT"
else
    exit 1
fi
FAKE_RUSTC
mkdir -p "$tmp/fake-rust-sysroot/lib/rustlib/x86_64-unknown-linux-gnu/bin"
printf '#!/usr/bin/env bash
' >"$tmp/fake-rust-sysroot/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld"
chmod +x "$fake_bin/make" "$fake_bin/rustc" \
    "$tmp/fake-rust-sysroot/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld"
mkdir -p "$tmp/custom-musl/lib/pkgconfig"
printf 'fake musl libseccomp\n' >"$tmp/custom-musl/lib/libseccomp.a"
printf 'prefix=%s\n' "$tmp/custom-musl" >"$tmp/custom-musl/lib/pkgconfig/libseccomp.pc"
export FAKE_RUST_SYSROOT="$tmp/fake-rust-sysroot"
PATH="$fake_bin:$PATH" CARGO_HOME=/environment/cargo rpmbuild -bc --nodeps --target=x86_64 \
    --define "_topdir $fake/rpmbuild" \
    --define "musl_lib_prefix $tmp/custom-musl" \
    --define "_tmppath $fake/rpmbuild/TMP" \
    "$fake/rpmbuild/SPECS/kata-shim-agent.spec" >"$tmp/rpm-compile" 2>&1 \
    || { cat "$tmp/rpm-compile" >&2; fail 'the build stage accepts the fake x86_64 environment'; }
test "$(wc -l <"$tmp/fake-build.log" | tr -d ' ')" = 2 \
    || fail 'the spec builds exactly runtime-rs and agent'

: >"$tmp/fake-build.log"
PATH="$fake_bin:$PATH" CARGO_HOME=/environment/cargo MUSL_LIBSECCOMP_ROOT="$tmp/custom-musl" \
    rpmbuild -bc --nodeps --target=x86_64 \
    --define "_topdir $fake/rpmbuild" \
    --define "_tmppath $fake/rpmbuild/TMP" \
    "$fake/rpmbuild/SPECS/kata-shim-agent.spec" >/dev/null 2>&1
grep -q "libseccomp=$prepared_source/native-prefix/lib" "$tmp/fake-build.log" \
    || fail 'the spec automatically locates a musl libseccomp installation'

: >"$tmp/fake-build.log"
PATH="$fake_bin:$PATH" CARGO_HOME=/environment/cargo KATA_BUILD_TARGET=runtime \
    rpmbuild -bc --nodeps --target=x86_64 \
    --define "_topdir $fake/rpmbuild" \
    --define "_tmppath $fake/rpmbuild/TMP" \
    --define "musl_lib_prefix $tmp/custom-musl" \
    "$fake/rpmbuild/SPECS/kata-shim-agent.spec" >/dev/null 2>&1
grep -q 'src/runtime-rs' "$tmp/fake-build.log" \
    || fail 'runtime-only build includes runtime-rs'
if grep -q 'src/agent' "$tmp/fake-build.log"; then
    fail 'runtime-only build excludes agent'
fi

: >"$tmp/fake-build.log"
PATH="$fake_bin:$PATH" CARGO_HOME=/environment/cargo KATA_BUILD_TARGET=agent \
    rpmbuild -bc --nodeps --target=x86_64 \
    --define "_topdir $fake/rpmbuild" \
    --define "_tmppath $fake/rpmbuild/TMP" \
    --define "musl_lib_prefix $tmp/custom-musl" \
    "$fake/rpmbuild/SPECS/kata-shim-agent.spec" >/dev/null 2>&1
grep -q 'src/agent' "$tmp/fake-build.log" \
    || fail 'agent-only build includes agent'
if grep -q 'src/runtime-rs' "$tmp/fake-build.log"; then
    fail 'agent-only build excludes runtime-rs'
fi

grep -q "^offline=false cargo_home=/environment/cargo tmpdir=$prepared_source/.tmp libseccomp=$prepared_source/native-prefix/lib flags=.*rust-lld" "$tmp/fake-build.log" \
    || fail 'Cargo, TMPDIR, rust-lld, and command-line libseccomp path use the build environment'

mkdir -p "$prepared_source/target/x86_64-unknown-linux-musl/release"
printf 'fake shim\n' >"$prepared_source/target/x86_64-unknown-linux-musl/release/containerd-shim-kata-v2"
printf 'fake agent\n' >"$prepared_source/target/x86_64-unknown-linux-musl/release/kata-agent"
chmod +x "$prepared_source/target/x86_64-unknown-linux-musl/release/containerd-shim-kata-v2" \
    "$prepared_source/target/x86_64-unknown-linux-musl/release/kata-agent"
rpmbuild -bi --short-circuit --nodeps --target=x86_64 \
    --define "_topdir $fake/rpmbuild" \
    --define "_tmppath $fake/rpmbuild/TMP" \
    "$fake/rpmbuild/SPECS/kata-shim-agent.spec" >"$tmp/rpm-install" 2>&1 \
    || { cat "$tmp/rpm-install" >&2; fail 'the install stage finds unified-workspace binaries'; }

printf 'PASS: Git-only vendor SRPM and environment registry builds'
