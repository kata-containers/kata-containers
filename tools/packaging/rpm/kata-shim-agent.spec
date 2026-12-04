%global kata_version 3.28.0
%global kata_commit 904689b8166e1e3b991d01bacebea879000ca644
%global kata_short_commit 904689b81
%global kata_build_target %{getenv:KATA_BUILD_TARGET}
%if "%{kata_build_target}" == ""
%global kata_build_target all
%endif
%global debug_package %{nil}

Name:           kata-shim
Version:        %{kata_version}
Release:        1.g%{kata_short_commit}%{?dist}
Summary:        Kata Containers Rust shim and agent
License:        Apache-2.0
URL:            https://github.com/kata-containers/kata-containers
ExclusiveArch:  x86_64

Source0:        %{kata_version}-%{kata_short_commit}/kata-containers-%{kata_version}-%{kata_short_commit}.tar.gz
Source1:        %{kata_version}-%{kata_short_commit}/kata-git-vendor-%{kata_version}-%{kata_short_commit}.tar.gz
Source2:        kata-runtime-vendor-config.toml
Source3:        kata-agent-vendor-config.toml
Source4:        kata-deps-manifest.txt
Source5:        kata-runtime-Cargo.lock
Source6:        gperf-3.3.tar.gz
Source7:        libseccomp-2.6.1.tar.gz

# rust-toolchain.toml and its x86_64-unknown-linux-musl target must be installed.
# The unversioned RPM requirements permit a newer rustup toolchain in PATH.
BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  gcc
BuildRequires:  make
BuildRequires:  musl-gcc
BuildRequires:  musl-devel
BuildRequires:  protobuf-compiler
BuildRequires:  protobuf-devel
BuildRequires:  gcc-c++
BuildRequires:  pkgconf-pkg-config

%description
Kata Containers Rust containerd shim, built only for x86_64 with musl.

%package -n kata-agent
Summary:        Kata Containers guest agent
ExclusiveArch:  x86_64

%description -n kata-agent
Kata Containers guest agent, built only for x86_64 with musl.

%prep
%setup -q -n kata-containers-%{kata_version}-%{kata_short_commit}
tar -xzf %{SOURCE1}
cp %{SOURCE5} Cargo.lock

mkdir -p .cargo native
tar -xzf %{SOURCE6} -C native
tar -xzf %{SOURCE7} -C native
vendor_root=$PWD/vendor
sed "s|@VENDOR_DIR@|$vendor_root/git|g" %{SOURCE2} \
    >.cargo/config.toml
sed "s|@VENDOR_DIR@|$vendor_root/git|g" %{SOURCE3} \
    >>src/agent/.cargo/config.toml

%build
export CARGO_NET_OFFLINE=false
export CARGO_INCREMENTAL=0
RUST_SYSROOT=$(rustc --print sysroot --target x86_64-unknown-linux-musl)
RUST_LLD="$RUST_SYSROOT/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld"
test -x "$RUST_LLD"
export CC=musl-gcc
export CXX=g++
export EXTRA_RUSTFLAGS="-C linker=$RUST_LLD -C debuginfo=0"
export TMPDIR="$PWD/.tmp"
mkdir -p "$TMPDIR"
%if "%{kata_build_target}" != "runtime"
native_prefix=$PWD/native-prefix
mkdir -p "$native_prefix"
(
    cd native/gperf-3.3
    CC=gcc CXX=g++ ./configure --prefix="$native_prefix"
    make -j${CARGO_BUILD_JOBS:-16} CC=gcc CXX=g++
    make install
)
export PATH="$native_prefix/bin:$PATH"
headers="$PWD/kernel-headers"
mkdir -p "$headers"
for dir in linux asm asm-generic; do
    [[ -e $headers/$dir ]] || ln -s "/usr/include/$dir" "$headers/$dir"
done
(
    cd native/libseccomp-2.6.1
    CC=musl-gcc LDFLAGS=-static CPPFLAGS="-I$headers" \
        ./configure --prefix="$native_prefix" \
        CFLAGS="-U_FORTIFY_SOURCE -D_FORTIFY_SOURCE=1 -O2" --enable-static
    make -j${CARGO_BUILD_JOBS:-16} CPPFLAGS="-I$headers"
    make install
)
%endif
export LIBSECCOMP_LINK_TYPE=static
export LIBSECCOMP_LIB_PATH="$native_prefix/lib"
export PKG_CONFIG_PATH="$native_prefix/lib/pkgconfig"
case "%{kata_build_target}" in
    all|runtime|agent) ;;
    *) printf 'Invalid KATA_BUILD_TARGET: %s\n' "%{kata_build_target}" >&2; exit 1 ;;
esac
%if "%{kata_build_target}" != "agent"
make -C src/runtime-rs \
    ARCH=x86_64 LIBC=musl BUILD_TYPE=release \
    COMMIT=%{kata_commit} \
    EXTRA_RUSTFLAGS="$EXTRA_RUSTFLAGS"
%endif

%if "%{kata_build_target}" != "runtime"
make -C src/agent \
    ARCH=x86_64 LIBC=musl BUILD_TYPE=release \
    COMMIT=%{kata_commit} SECCOMP=yes \
    EXTRA_RUSTFLAGS="$EXTRA_RUSTFLAGS"
%endif

%install
rm -rf %{buildroot}
mkdir -p %{buildroot}/usr/bin
%if "%{kata_build_target}" != "agent"
install -m 0755 \
    target/x86_64-unknown-linux-musl/release/containerd-shim-kata-v2 \
    %{buildroot}/usr/bin/containerd-shim-kata-v2
%endif
if test -f src/agent/Cargo.lock; then
    agent_target=src/agent/target/x86_64-unknown-linux-musl/release/kata-agent
else
    agent_target=target/x86_64-unknown-linux-musl/release/kata-agent
fi
%if "%{kata_build_target}" != "runtime"
install -m 0755 "$agent_target" %{buildroot}/usr/bin/kata-agent
%endif

%if "%{kata_build_target}" != "agent"
%files
%license LICENSE
/usr/bin/containerd-shim-kata-v2
%endif

%if "%{kata_build_target}" != "runtime"
%files -n kata-agent
%license LICENSE
/usr/bin/kata-agent
%endif
