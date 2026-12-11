//! CyIME 剪贴板同步（macOS 端）——协议与配置层。
//!
//! 这里只放与平台无关的部分：配置读写、v1 profile 校验、HTTP 服务端。
//! NSPasteboard 与状态栏界面在 bin 里（`src/clipboard.rs`、`src/menu.rs`），
//! 通过 [`server::ClipboardPort`] 接进来，于是协议层可以在 Linux 上跑真实 HTTP 测试。

pub mod cache;
pub mod clipboard_types;
pub mod config;
pub mod net;
pub mod profile;
pub mod server;
pub mod v2;
