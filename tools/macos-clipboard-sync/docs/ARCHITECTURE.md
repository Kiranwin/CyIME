# 架构与模块职责

本文面向需要修改 macOS 剪贴板同步端的人。工程位于 CyIME 仓库的 `tools/macos-clipboard-sync/`，由 Rust 编写。协议与状态逻辑放在可跨平台编译的库中，macOS 菜单栏、系统剪贴板、Bonjour 与系统二维码由可执行程序实现。

## 启动与依赖方向

```text
src/main.rs
  ├─ config::Config::load_or_create()
  ├─ server::Shared（配置 + ClipboardPort）
  └─ menu::App（macOS 菜单栏应用）
       ├─ clipboard::MacClipboard（NSPasteboard）
       └─ macos_v2::SecureSync（v2 生命周期、二维码、Bonjour、推送）

src/lib.rs（平台无关协议库）
  ├─ v1：config / profile / cache / clipboard_types / server
  ├─ v2：pairing / http / tls / listener / storage / clock / push
  └─ net（局域网 IPv4 与时间格式）
```

`server::ClipboardPort` 是平台边界。HTTP 协议只依赖这个 trait，因此协议集成测试可以用内存剪贴板，不需要 macOS。macOS 的 `MacClipboard` 提供正式实现。v2 路由也通过共享的剪贴板 trait 读写数据。

## v1 请求流程

手机作为客户端，通过明文 HTTP 和 Basic 认证访问 `/api/clipboard`。GET 从共享状态读取稳定缓存快照，并生成 profile、ETag 或 204。PUT 校验请求体和剪贴板写入基线，再委托给 `ClipboardPort` 写入。写入结果映射为协议状态码。

`clipboard.rs` 使用 NSPasteboard 的 `changeCount` 减少不必要的读取，并负责敏感类型过滤、类型与文本快照一致性、写后回读确认。`cache.rs` 只管理最近一次稳定快照及其版本。修改这些逻辑时，保持缓存版本与系统实际剪贴板的关系，详情见 [HANDOFF.md](../HANDOFF.md) 的不变式和故障记录。

## v2 请求流程

1. `macos_v2.rs` 管理 v2 服务启停，创建二维码图像，发布 Bonjour 服务，并观察本机剪贴板变化以调度推送。
2. `pairing.rs` 生成和校验短时配对数据。`tls.rs` 创建本机身份并按证书 SHA-256 指纹固定远端身份。
3. `listener.rs` 接受 TLS 连接并循环处理 HTTP/1.1 请求。`http.rs` 提供两侧共用的轻量请求与响应解析。
4. `v2/mod.rs` 路由配对、状态、剪贴板和手机推送目标登记请求。设备记录由 `storage.rs` 持久化。
5. `clock.rs` 为剪贴板条目排序。手机注册的接收端由 `push.rs` 主动连接，固定手机证书指纹后推送。

协议字段与行为需要和安卓端保持一致。源码注释标出主要契约文件。添加或调整端点时，查阅安卓端对应实现并更新 `tests/v2_protocol.rs` 的端到端覆盖。

## 源码文件索引

| 文件 | 职责 |
| --- | --- |
| `src/main.rs` | 程序入口，初始化配置、共享服务状态和 AppKit 状态栏应用。 |
| `src/lib.rs` | 导出平台无关的协议、配置和缓存模块。 |
| `src/config.rs` | 用户配置读写、默认值、v1 配对码生成与校验。 |
| `src/profile.rs` | v1 profile 编解码约束、文本过滤、ETag、哈希和响应体大小。 |
| `src/cache.rs` | 最近一次稳定剪贴板快照与版本状态机。 |
| `src/clipboard_types.rs` | 敏感、临时和文件类型的过滤规则。 |
| `src/server.rs` | v1 HTTP 监听、认证、路由、响应状态和共享状态。 |
| `src/net.rs` | 局域网 IPv4 地址枚举和时间显示格式。 |
| `src/clipboard.rs` | macOS NSPasteboard 读写、缓存更新、类型过滤和写入确认。 |
| `src/menu.rs` | 状态栏图标、菜单项、对话框以及用户操作和服务状态联动。 |
| `src/macos_v2.rs` | macOS v2 服务生命周期、二维码渲染、Bonjour 与剪贴板变化推送调度。 |
| `src/v2/mod.rs` | v2 共享状态、数据类型、HTTP 路由和端点业务逻辑。 |
| `src/v2/clock.rs` | v2 剪贴板 `stamp` 的排序规则。 |
| `src/v2/pairing.rs` | 二维码 offer、配对请求、令牌和本地地址验证。 |
| `src/v2/http.rs` | v2 HTTP/1.1 请求响应读写，供服务端和推送客户端共用。 |
| `src/v2/tls.rs` | 自签身份生成、证书指纹和 TLS 证书固定。 |
| `src/v2/listener.rs` | TLS socket、连接循环及其到 v2 路由的适配。 |
| `src/v2/storage.rs` | TLS 身份和已配对设备记录的本地持久化。 |
| `src/v2/push.rs` | 到已登记手机的 TLS 推送和失败重试节奏。 |
| `tests/protocol.rs` | v1 真实 HTTP 协议集成测试，使用内存剪贴板。 |
| `tests/v2_protocol.rs` | v2 TLS/HTTP 配对、同步、推送与设备生命周期集成测试。 |
| `bundle.sh` | 编译并组装 macOS `.app`，支持本机架构或 universal。 |
| `scripts/cc-darwin.sh` | Linux 上交叉检查 Apple 目标时供 `cc` 使用的 Zig 包装脚本。 |

## 按需求找修改位置

| 需求 | 首要位置 |
| --- | --- |
| 调整 v1 请求字段、状态码、认证或 ETag | `src/profile.rs`、`src/server.rs` 与 `tests/protocol.rs` |
| 改剪贴板内容过滤或安全写入 | `src/clipboard_types.rs`、`src/clipboard.rs` |
| 增加配置项或调整默认值 | `src/config.rs`，再检查 `src/menu.rs` 的设置入口 |
| 调整菜单、弹窗或状态显示 | `src/menu.rs` |
| 改 v2 配对字段、路由或方向语义 | `src/v2/pairing.rs`、`src/v2/mod.rs` 与 `tests/v2_protocol.rs` |
| 改 TLS、监听或 Bonjour | `src/v2/tls.rs`、`src/v2/listener.rs`、`src/macos_v2.rs` |
| 改 v2 主动推送 | `src/v2/push.rs`、`src/macos_v2.rs` 与 `tests/v2_protocol.rs` |
| 改 App 名称、Bundle ID 或打包产物 | `bundle.sh` |

协议行为、配置格式或用户可见操作发生变化时，同步更新 README 和开发文档。真机验收状态更新在 HANDOFF 中记录。
