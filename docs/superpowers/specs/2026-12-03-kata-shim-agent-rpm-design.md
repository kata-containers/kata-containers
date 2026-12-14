# Kata shim/agent 动态 Git-vendor SRPM 设计

## 构建流程

1. 阿里云运行 `download-deps.sh` 下载当前源码 lockfile 中的 Git 包。
2. 本机运行 `build-rpm.sh` 直接生成当前仓库 HEAD 的 SRPM。
3. 将 SRPM 上传到 x86_64 `test_w`，使用环境 Cargo registry 和 musl
   libseccomp 编译 shim/agent RPM。

`build-rpm.sh` 无参数时解析当前仓库 HEAD；可用 `KATA_SOURCE_REPO` 和
`KATA_REVISION` 覆盖。SRPM 内 spec 会写入实际 version、完整 commit 和短 commit，
不再绑定历史版本。Git 依赖缓存以 lockfile 摘要和 vendor 格式为键，源码 commit
变化但 lockfile 不变时，只重新生成源码包和 SRPM，不重新下载 Git 依赖。

## 依赖处理

`download-deps.sh` 使用 `cargo metadata --all-features --locked` 动态发现 Git
包，兼容统一或 split workspace。每个 Git crate 通过 `cargo package` 生成独立
manifest 和 checksum，SRPM 不包含全量 registry vendor。crates.io 由构建环境的
Cargo 镜像和缓存负责。

spec 仅对 Git source 做本地 replacement，设置 `CARGO_NET_OFFLINE=false`；C/C++
使用 `musl-gcc`，最终 Rust 链接使用 self-contained `rust-lld`，避免 openEuler
musl-gcc specs 导致的 `_DYNAMIC` 启动错误。agent 默认保留 `SECCOMP=yes`，通过
SRPM 内置 gperf-3.3 和 libseccomp-2.6.1 源码，在 `%build` 中先构建
musl 静态 libseccomp，再编译 runtime/agent；不依赖系统预装库或
`LIBSECCOMP_LIB_PATH`。

统一 workspace 的 agent 从根 `target/` 安装，旧 split workspace 从
`src/agent/target/` 安装。所有构建均限定 x86_64、musl、release。

## 验证

脚本测试覆盖动态 HEAD、SRPM 内版本、Git-only 配置、环境 Cargo Home、musl
链接器和统一 workspace 安装路径。实际验证包括阿里云 Git 下载、本机直接
SRPM 构建以及 `test_w` 完整 rebuild 和 RPM 内容/架构/静态链接审计。

## 分阶段低带宽模式

`download-deps.sh metadata` 在本机生成源码、配置和 `git-packages.tsv`；只把
清单和 manifest 上传到阿里云。`download-deps.sh vendor` 在阿里云按清单下载并
打包 Git crate，不执行 Kata Cargo metadata。只下载 vendor 压缩包回本机后执行
`download-deps.sh finalize` 生成 SHA256，再由 `build-rpm.sh PREPARED_DIR` 生成
SRPM。无 mode 的原完整流程保持兼容，lockfile 缓存规则不变。
