# 开发与维护指南

## 环境

- Rust 1.88 或更新版本，依赖由 `Cargo.lock` 锁定。
- 协议逻辑和集成测试可在 macOS 或 Linux 上运行。
- 菜单栏应用、NSPasteboard、Core Image 二维码与 `.app` 打包需要 macOS 和 Xcode 命令行工具。
- universal 应用需要 Rust 的 `aarch64-apple-darwin` 与 `x86_64-apple-darwin` 两个 target。

## 常用命令

在 `tools/macos-clipboard-sync/` 目录执行：

```sh
# 运行协议层和集成测试
cargo test --locked --all-targets

# 构建开发版
cargo build --locked

# 在 macOS 上运行状态栏应用
cargo run --release

# 生成当前 Mac 架构的 app
./bundle.sh

# 编译 arm64 与 x86_64 并合并为 universal app
./bundle.sh universal
```

`bundle.sh` 将 `.app` 写入 `dist/Clipboard Sync for macOS.app`，使用 ad-hoc 签名。发布版本是否通过 Apple notarization 需要单独确认，不能从本地签名推断。

Linux 交叉检查 Apple target 的命令和工具依赖记录在 [HANDOFF.md](../HANDOFF.md) 的“跨平台开发的一个坑”部分。macOS 本机构建不要设置 `CC_aarch64_apple_darwin`。

## 测试选择

- 纯逻辑规则优先放入 `src/lib.rs` 导出的平台无关模块，并为规则补充单测。
- v1 协议变化在 `tests/protocol.rs` 加真实 HTTP 覆盖。
- v2 配对、TLS、HTTP、同步方向、推送和持久化变化在 `tests/v2_protocol.rs` 增加端到端用例。
- AppKit 菜单、NSPasteboard 和 Bonjour 行为需要 macOS 环境核对。编译与协议测试不能替代安卓真机扫码和双向同步验收。

测试文件在 `tests/`，模块单测随实现放在 `src/`。如只需快速覆盖协议，可用：

```sh
cargo test --locked --lib --test protocol --test v2_protocol
```

## 本地状态与数据

运行时文件位于 `~/Library/Application Support/CyIME-ClipboardSync/`：

- `config.json` 保存 v1/v2 端口、开关和配对码。
- `v2-identity.json` 保存 v2 服务身份，包括证书和私钥。
- `v2-devices.json` 保存配对记录、令牌哈希和推送授权。

协议测试使用临时数据或内存剪贴板，不应依赖开发者真实配置。重置配对状态时，应通过应用菜单解除设备，或在确认应用已退出后备份并移除对应运行时文件。

## 修改时的维护顺序

1. 先确定改动属于协议层、macOS 适配层还是菜单界面，并检查相应模块的现有不变式。
2. 若改动涉及安卓协议，核对 `v2/mod.rs`、`pairing.rs` 等源码注释列出的 Android 契约实现。
3. 在平台无关层实现可测试逻辑，将系统 API 留在 macOS 适配模块。
4. 运行受影响的测试组。若触及剪贴板、菜单栏或 Bonjour，再在 macOS 上构建并验证对应系统行为。
5. 更新 README 的用户操作说明、本文的开发入口，以及 HANDOFF 中的验收状态或已知边界。

## 发版前核对

- `Cargo.toml` 版本、菜单栏显示名称、Bundle ID 和发布说明一致。
- 在目标架构构建 `.app`。通用版需要检查产物同时包含 arm64 和 x86_64。
- 在干净的用户数据目录首次启动，确认默认配置、服务开关和端口符合预期。
- 检查配置升级、重启后的 TLS 身份与设备记录保留，以及解除配对后的令牌失效。
- 对实际发布的归档计算 SHA-256，并在另一目录解压验证文件完整性。
- 将未完成的安卓真机、网络环境或旧机器验收写入 HANDOFF，避免把自动化测试结果描述为真机验证。
