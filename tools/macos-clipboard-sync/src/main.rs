//! CyIME 剪贴板同步 macOS 菜单栏应用。

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!(
        "CyIME 剪贴板同步只能在 macOS 上运行；协议层可用 `cargo test --lib` 在其他平台验证。"
    );
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
mod clipboard;
#[cfg(target_os = "macos")]
mod macos_v2;
#[cfg(target_os = "macos")]
mod menu;

#[cfg(target_os = "macos")]
fn main() {
    use std::sync::Arc;

    use objc2::runtime::ProtocolObject;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};

    use cyime_clipboard_sync::config::{self, SharedConfig};
    use cyime_clipboard_sync::server::Shared;

    use crate::clipboard::MacClipboard;

    let Some(mtm) = MainThreadMarker::new() else {
        eprintln!("必须在主线程启动。");
        std::process::exit(1);
    };

    let (config, warning) = config::Config::load_or_create();
    let shared = Arc::new(Shared::new(
        SharedConfig::new(config),
        Box::new(MacClipboard::new()),
    ));

    let app = NSApplication::sharedApplication(mtm);
    // 只在状态栏出现，不占 Dock、不抢焦点。
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let delegate = menu::App::new(mtm, shared, warning);
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));

    app.run();
}
