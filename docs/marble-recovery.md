# Skyward 0.6.1 for Marble

[简体中文首页](../README.zh-CN.md) · [English overview](../README.md) · [Upstream v0.6.1](https://github.com/kirklin/skyward/tree/v0.6.1)

**Maintainer · LazyBones**

Device family · Redmi Note 12 Turbo / POCO F5 (`marble`, SM7475)

The same kernel-less Recovery uses the active slot's kernel. The commands below build the tools offline from a populated dependency cache or online from the locked sources. Packaging also requires an exact Recovery base and external module sets. The resulting intermediate image needs separate signing and validation.

## 设备识别与界面

| 认证型号 | 关于本机标题 |
|---|---|
| 23049RAD8C | REDMI Note 12 Turbo |
| 23049PCD8G / 23049PCD8I | POCO F5 |

处理器显示为第二代骁龙® 7+ 移动平台（Snapdragon 7+ Gen 2）。屏幕为 6.67 英寸、2400 × 1080。内存和存储容量按运行时信息计算。参数卡片底部预留 48 dp，方便滚动查看分辨率标签。

## 驱动从哪里来

1. [初始化规则](../profiles/init.recovery.marble.rc)调用[加载脚本](../profiles/load-marble.sh)，只接受当前槽位 `_a` 或 `_b`。按运行内核选择 [5.10](../profiles/marble-510.toml) 或 [6.6](../devices/marble.toml) 配置。
2. 从当前槽的 `vendor_boot` 读取 ramdisk，在内存目录 `/tmp/vendor_modules` 建立模块索引。[依赖解析器](../crates/skyward-modules/src/lib.rs)还会查找已合并的模块目录及已挂载的 `vendor_dlkm`、`vendor`、`system_dlkm`。例如测试用的 6.6 驱动中，显示、触控和无线网络都需要从 `vendor_dlkm` 补齐。
3. 缺少文件时才查同系列内置驱动。已有模块加载失败时，不继续尝试其他签名的同名副本。模块仍受运行内核的签名、版本及符号 CRC 检查约束。更新内核时要保留配套的启动和驱动分区。Recovery 的 AVB 签名与驱动签名分开验证。

## 更新与 fastbootd

- 本地安装与普通 sideload 共用快照检查。OTA 和传统脚本 ZIP 在确认后重新检查。状态无法读取或存在未完成的更新时，暂停安装。脚本包也可能改写动态分区，签名验证不能替代快照检查。
- 请在「高级 > 系统更新」查看更新状态。常规 A/B 更新有可靠来源时显示来源槽、目标槽和当前槽。写入未完成、等待启动、正在合并、待清理、合并失败分别提示。由 Android 管理的快照交给系统处理。没有确认所有快照均已映射时，不显示手动合并按钮。
- 合并长时间没有可测进度时，每两分钟最多记录一次告警，不强制中断。遇到合并失败请保留错误码和日志，不要删除 OTA 文件或强行切槽。
- fastbootd 独占期间不启动合并线程。仅在快照状态明确空闲且驱动不全时，尝试只读映射当前槽的驱动分区。映射清理失败时停止进入 fastbootd。额外的内置模块集按实际内核版本匹配，保留内核模块验签。
- 离线测试覆盖状态分支、混合 ZIP 识别、模块依赖顺序、合并停滞告警及错误恢复。实际 OTA 合并、模块加载、显示和 USB 枚举仍需在对应设备和内核上验证。

## Build and test / 编译与测试

Use Linux, the [pinned Rust toolchain](../rust-toolchain.toml), Android NDK r29 and cargo-ndk 4.1.2. Set `ANDROID_NDK_HOME` to the NDK directory. Run from the repository root.

```bash
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo ndk -t arm64-v8a --platform 30 clippy --locked --workspace --all-targets -- -D warnings
cargo ndk -t arm64-v8a --platform 30 build --locked --release -p skyward
RUSTFLAGS="-C target-feature=+crt-static" cargo ndk -t arm64-v8a --platform 30 build \
  --locked --release -p skyward-system-init -p skyward-install \
  --bin system-init --bin skyward-tools --target-dir target/system-init
cargo build --release --locked -p skyward-pack -p skyward-preview
```

The [workflow](../.github/workflows/build.yml) runs checks and builds tools on branch pushes when Actions is enabled. Select `marble` on a manual run for the same checks and tools. The generic stock download and packaging jobs exclude Marble.

## Local packaging / 本地封装

The [packer](../crates/skyward-pack/src/main.rs) checks the SHA-256 of the kernel-less r2 base before unpacking. The base, proprietary files, module binaries and signing keys are **not distributed here**.

| Input | Required content |
|---|---|
| `$BASE` | r2 Recovery with SHA-256 `da43d6881d586c4e8898844ae68d4a8a3a481c07204623c724ac79bbd3e89634` |
| `$STOCK_KO` | Directory containing the original 5.10 fallback set, 51 modules matching [stock/modules.dep](../profiles/stock/modules.dep) |
| `$RUN6_KO` | Directory containing the 6.6 fallback set, 96 modules matching [run6/modules.dep](../profiles/run6/modules.dep) |

Set these three variables to absolute paths. Use a fresh staging directory so that module binaries stay outside the source tree. Verify the module set against its own kernel and signing certificate before packing.

```bash
set -eu
stage=$(mktemp -d)
cp -R profiles "$stage/"
cp "${STOCK_KO:?}"/*.ko "$stage/profiles/stock/"
cp "${RUN6_KO:?}"/*.ko "$stage/profiles/run6/"
static=target/system-init/aarch64-linux-android/release
target/release/skyward-pack marble-refresh "${BASE:?}" \
  target/aarch64-linux-android/release/skyward "$static/system-init" \
  "$static/skyward-tools" devices/marble.toml "$stage/profiles" "$stage/raw.img"
printf 'Unsigned intermediate image at %s\n' "$stage/raw.img"
```

**Do not flash the intermediate image.** 本地参考镜像是 Android v4、100 MiB，使用 LZ4 legacy ramdisk。成品需按目标设备的 AVB 信任链及回滚参数单独签名、验签并重新解包核对文件内容和权限。

## 已有离线证据

本次同步使用 Rust 1.100.0 和 cargo-ndk 4.1.2 复核。主机与 Android arm64 的 Clippy 检查均通过，工作区测试 1,182 项通过、0 项失败、1 项跳过。`installed_rom_matches_recorded_vendor_patch` 需要只读挂载已安装的 ROM 并提供实测系统属性，未计入通过项。

以下数字来自本次同步前的 0.6.1 Marble 离线验收。QEMU 模拟槽位和内核版本，使用实际工具提取驱动并计算加载顺序。表内为计划选用数量，未在手机上插入模块。

| 样本 | 槽位 | vendor_boot 选取 | vendor_dlkm 补齐 | 静态兜底 |
|---|---|---:|---:|---:|
| OS3.0.5.0 / 5.10 | A | 77 | 2 | 0 |
| 6.6.165 Rootless | B | 38 | 58 | 0 |
| 6.6.165 Nova | A | 38 | 58 | 0 |

两套 6.6 样本各自通过配套证书验证，互换证书后抽查的模块被拒绝。已有本地签名镜像通过 AVB 和 ramdisk 回读检查。以上结论只覆盖这些样本。

## 使用边界与后续验收

- **解密**依赖系统提供的 KeyMint、Gatekeeper 和安全服务。需要分别验证 Android 14–16 密码、图案、主用户及可选用户不可用时的行为。
- **驱动**先检查两代内核实际加载来源及启动日志，再测触控、显示、背光、振动、充电、USB、WPA2/WPA3 及隐藏网络。门户认证目前仅能检测，尚缺网页登录。
- **安装和恢复**需要单独验证刷包暂存、MTP、动态分区和 OTA 后重刷。内置 `7za` 和 `depmod` 仅覆盖恢复环境所需的命令子集。双系统启动异常会尝试返回 Recovery，仍需实现自动回到主系统。
- **更新**仍使用[上游发布查询](../crates/skyward-net/src/github.rs)。此 Fork 尚未提供独立的镜像更新源。上游通用机型安装步骤不适用于 Marble。

## OTA3 的空更新处理与振动探测

遇到「更新未写入完成」，先在 Android 内检查是否有更新正在进行。只有确定放弃这次更新时，才在「高级 → 系统更新」滑动取消空更新。仅有裸 `Initiated` 标记且未发现快照、COW、引导切换或合并证据时提供此操作。确认后重新检查并将原记录移至 `/metadata/ota/skyward-initiated-backup/state`，保留已有备份。普通安装和 sideload 不会自行取消更新。

检查失败时保持保护。请提供内核日志里的 `OTA record protected`，不要手动清空 OTA 目录。若启动后仍无振动，请同时记录内核版本和 `Marble haptics`、`motor probe`、`haptics click failed` 相关日志。5.10 和 6.6 各自使用匹配的模块依赖，节点延迟注册时最多重试五次。
