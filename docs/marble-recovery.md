# Skyward 0.6.1 for Marble

[简体中文首页](../README.zh-CN.md) · [English overview](../README.md) · [Upstream v0.6.1](https://github.com/kirklin/skyward/tree/v0.6.1)

**Maintainer · LazyBones**

Device family · REDMI Note 12 Turbo / POCO F5 (`marble`, SM7475)

The same kernel-less Recovery uses the active slot's kernel. Branch pushes and manual `workflow_dispatch` runs automatically compile Linux 6.6 signed `.ko` modules directly from [`LazyBonesLZY/Marble-6.6-Porting`](https://github.com/LazyBonesLZY/Marble-6.6-Porting) (`marble66-cos17`, cached by kernel commit SHA), bundle official `tiann/KernelSU` v3.3.2 (`kernelsu.ko` + `ksuinit`), preserve `dwc3-msm` USB OTG DRD (with ADSP remoteproc), exclude WLAN bloat, and package + AVB-sign a directly flashable 100 MiB `recovery.img`.

## 设备识别与界面

| 认证型号 | 关于本机标题 |
|---|---|
| 23049RAD8C | REDMI Note 12 Turbo |
| 23049PCD8G / 23049PCD8I | POCO F5 |

处理器显示为第二代骁龙® 7+ 移动平台（Snapdragon 7+ Gen 2）。屏幕为 6.67 英寸、2400 × 1080（居中挖孔 + 96px 圆角状态栏对齐），默认开启深色模式（Dark）与 `mtp,adb`。

## 驱动从哪里来

1. [初始化规则](../profiles/init.recovery.marble.rc)调用[加载脚本](../profiles/load-marble.sh)，只接受当前槽位 `_a` 或 `_b`。按运行内核选择 [6.6](../devices/marble.toml)（或在检测到 5.10 内核时回退读取 [5.10](../profiles/marble-510.toml)，依赖系统分区中的 5.10 模块）配置。
2. 从当前槽的 `vendor_boot` 读取 ramdisk，在内存目录 `/tmp/vendor_modules` 建立模块索引；加载触控驱动前会将 `vendor`/`odm` 触控固件软链至 `/system/etc/firmware`。[依赖解析器](../crates/skyward-modules/src/lib.rs)还会查找已合并的模块目录及已挂载的 `vendor_dlkm`、`vendor`、`system_dlkm`。
3. 缺少文件时才查 `lib/modules/6.6` 内置驱动集（由 Actions 直接从 `LazyBonesLZY/Marble-6.6-Porting` 编译签名并注入，包含显示、Goodix 触控、PMIC、USB/OTG/fastbootd、ADSP remoteproc `qcom_q6v5_pas`/`ucsi_qti_glink`/`nb7vpq904m`、TEE/KeyMint、电池与振动驱动，已精简 WLAN 模块）。已有模块加载失败时，不继续尝试其他签名的同名副本。模块仍受运行内核的签名、版本及符号 CRC 检查约束。Actions 同时上传与内置模块同次签名的 `marble66-kernel-*` 配套内核包（`Image`、`early.tar.zst`、`modules.tar.zst`）。

## GitHub Actions 自动构建 `recovery.img`

[`.github/workflows/build.yml`](../.github/workflows/build.yml)（与 [`ci/build.yml`](../ci/build.yml) 保持同步）在每次 `push` 与手动 `workflow_dispatch`（可选指定 `kernel_repo` / `kernel_ref`，默认 `LazyBonesLZY/Marble-6.6-Porting@marble66-cos17`）时执行：

1. **`marble-kernel-modules`**：解析远端内核仓库最新 Commit SHA，命中 `actions/cache` 时秒级恢复已签名的 6.6 模块包；未命中时自动拉取 `LazyBonesLZY/Marble-6.6-Porting` 编译 `Image` 与外部驱动并完成 CMS 模块签名，再由 [`scripts/stage_marble66_modules.py`](../scripts/stage_marble66_modules.py) 提取并校验全部 92+ 个 Recovery 6.6 驱动（含显示、触控、PMIC、USB/OTG/fastbootd、ADSP remoteproc、TEE/KeyMint、电池与振动，不含 WLAN）及传递依赖。
2. **`marble-recovery`**：运行 `skyward-pack marble-66` 剔除 5.10 冗余模块，注入最新 `skyward`、`system-init`、`skyward-tools`、官方 `tiann/KernelSU` v3.3.2 6.6 LKM（`/skyward/lkm/kernelsu.ko` 与 `/skyward/lkm/ksuinit`）、剥离了阻塞等待与 `dwc3-msm` 模式锁定的 `init.recovery.qcom.rc` 及 6.6 驱动集，随后调用 [`scripts/avb_sign_recovery.py`](../scripts/avb_sign_recovery.py)（使用 `MARBLE_AVB_KEY_PEM` Secret，未配置时打印警告并使用临时 RSA-2048 密钥）生成并校验 100 MiB（`104,857,600` 字节）`AVB0` `SHA256_RSA2048`（`rollback_index = 1`）签名与 `AVBf` 分区尾，直接产出 `recovery-marble-6.6-<ver>.img` 与 `.zip` 制品。

## Build and test / 本地编译与封装

Use Linux, the [pinned Rust toolchain](../rust-toolchain.toml), Android NDK r29, `lz4`, `python3-cryptography`, and cargo-ndk 4.1.2. Set `ANDROID_NDK_HOME` to the NDK directory. Run from the repository root.

```bash
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
python3 -m py_compile scripts/*.py && python3 -m unittest discover -s scripts -v
cargo ndk -t arm64-v8a --platform 30 clippy --locked --workspace --all-targets -- -D warnings
cargo ndk -t arm64-v8a --platform 30 build --locked --release -p skyward
RUSTFLAGS="-C target-feature=+crt-static" cargo ndk -t arm64-v8a --platform 30 build \
  --locked --release -p skyward-system-init -p skyward-install \
  --bin system-init --bin skyward-tools --target-dir target/system-init
cargo build --release --locked -p skyward-pack
```

本地使用 `Marble-6.6-Porting` 编译产物（`$KERNEL_ARTIFACTS/modules`）与无内核 Marble Recovery 底包（`$BASE`）直接封装并签名 100 MiB `recovery.img`（未传 `--ksu-lkm`/`--ksu-init` 且未传 `--no-builtin-ksu` 时会自动联网拉取并校验固定 SHA-256 的官方 `tiann/KernelSU` v3.3.2 资产；若 `$BASE` 为不含 Skyward 字体的原厂底包，请额外传入 `--font`、`--mono`、`--mono-license`）：

```bash
set -eu
stage=$(mktemp -d)
python3 scripts/stage_marble66_modules.py \
  --kernel-modules "${KERNEL_ARTIFACTS:?}/modules" \
  --profile-run6 profiles/run6 \
  --out "$stage/modules-66"
static=target/system-init/aarch64-linux-android/release
target/release/skyward-pack marble-66 \
  --base "${BASE:?}" \
  --binary target/aarch64-linux-android/release/skyward \
  --system-init "$static/system-init" \
  --tools "$static/skyward-tools" \
  --config devices/marble.toml \
  --profiles profiles \
  --modules-66 "$stage/modules-66" \
  --out "$stage/recovery.img"
python3 scripts/avb_sign_recovery.py \
  --image "$stage/recovery.img" \
  --partition recovery \
  --partition-size 104857600 \
  --rollback-index 1
```
