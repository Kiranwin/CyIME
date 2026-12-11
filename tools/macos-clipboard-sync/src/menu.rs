//! 状态栏图标 + 菜单。所有 UI 动作都在主线程上跑。

use std::cell::{OnceCell, RefCell};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSApplication, NSApplicationDelegate,
    NSControlStateValueOff, NSControlStateValueOn, NSImage, NSImageView, NSMenu, NSMenuDelegate,
    NSMenuItem, NSStatusBar, NSStatusItem, NSTextField, NSVariableStatusItemLength,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSNotification, NSObject, NSObjectProtocol, NSString,
};

use crate::macos_v2::{self, SecureSync};
use cyime_clipboard_sync::config::{self, Config};
use cyime_clipboard_sync::server::{self, RunningServer, Shared, SyncEvent};

const TITLE: &str = "Clipboard Sync for macOS";

const TAG_TOGGLE_SEND: isize = 1;
const TAG_COPY_ADDRESS: isize = 3;
const TAG_COPY_CODE: isize = 4;
const TAG_REGENERATE: isize = 5;
const TAG_SET_PORT: isize = 6;
const TAG_SET_CODE: isize = 7;
const TAG_ABOUT: isize = 8;
const TAG_QUIT: isize = 9;
const TAG_V2_ENABLE: isize = 10;
const TAG_V2_PAIR: isize = 11;
const TAG_V2_SEND: isize = 12;
const TAG_V2_RECEIVE: isize = 13;
const TAG_V2_PORT: isize = 14;
const TAG_V2_FORGET: isize = 15;
const TAG_V1_ENABLE: isize = 16;

/// 需要随状态变化更新的几项；其余菜单项建好后不再变。
struct Dynamic {
    head: Retained<NSMenuItem>,
    address: Retained<NSMenuItem>,
    code: Retained<NSMenuItem>,
    last: Retained<NSMenuItem>,
    send: Retained<NSMenuItem>,
    legacy_toggle: Retained<NSMenuItem>,
    secure_head: Retained<NSMenuItem>,
    secure_toggle: Retained<NSMenuItem>,
    secure_pair: Retained<NSMenuItem>,
    secure_send: Retained<NSMenuItem>,
    secure_receive: Retained<NSMenuItem>,
    secure_devices: Retained<NSMenuItem>,
}

pub struct AppIvars {
    shared: Arc<Shared>,
    status_item: OnceCell<Retained<NSStatusItem>>,
    menu: OnceCell<Retained<NSMenu>>,
    dynamic: OnceCell<Dynamic>,
    serv: RefCell<Option<RunningServer>>,
    secure: RefCell<Option<SecureSync>>,
    secure_message: RefCell<Option<String>>,
    /// 端口占用等运行时错误；有值时菜单第一行显示它。
    message: RefCell<Option<String>>,
    /// 启动时的配置读取警告，启动完成后弹一次。
    startup_warning: RefCell<Option<String>>,
}

define_class!(
    // SAFETY: NSObject 没有子类约束，本类型也不实现 Drop。
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = AppIvars]
    pub struct App;

    // SAFETY: NSObjectProtocol 无额外要求。
    unsafe impl NSObjectProtocol for App {}

    // SAFETY: NSApplicationDelegate 无额外要求。
    unsafe impl NSApplicationDelegate for App {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _notification: &NSNotification) {
            self.install_status_item();
            self.restart_server();
            self.restart_secure();
            self.refresh_menu();
            if let Some(warning) = self.ivars().startup_warning.borrow_mut().take() {
                self.warn("配置读取有问题", &warning);
            }
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn will_terminate(&self, _notification: &NSNotification) {
            self.ivars().secure.borrow_mut().take();
            self.stop_server();
        }
    }

    // SAFETY: NSMenuDelegate 无额外要求。
    unsafe impl NSMenuDelegate for App {
        #[unsafe(method(menuWillOpen:))]
        fn menu_will_open(&self, _menu: &NSMenu) {
            self.refresh_menu();
        }
    }

    impl App {
        #[unsafe(method(menuItemSelected:))]
        fn menu_item_selected(&self, sender: &NSMenuItem) {
            match sender.tag() {
                TAG_TOGGLE_SEND => self.toggle(|config| config.send_enabled = !config.send_enabled),
                TAG_COPY_ADDRESS => self.copy_secret(&self.address_text()),
                TAG_COPY_CODE => self.copy_secret(&self.ivars().shared.config.get().pairing_code),
                TAG_REGENERATE => self.regenerate_code(),
                TAG_SET_PORT => self.edit_port(),
                TAG_SET_CODE => self.edit_code(),
                TAG_ABOUT => self.show_about(),
                TAG_V2_ENABLE => self.toggle_secure(),
                TAG_V2_PAIR => self.show_qr(),
                TAG_V2_SEND => self.toggle_secure_direction(true),
                TAG_V2_RECEIVE => self.toggle_secure_direction(false),
                TAG_V2_PORT => self.edit_secure_port(),
                TAG_V2_FORGET => self.forget_device(sender),
                TAG_V1_ENABLE => self.toggle_legacy(),
                TAG_QUIT => {
                    self.stop_server();
                    NSApplication::sharedApplication(self.mtm()).terminate(None);
                }
                _ => {}
            }
            self.refresh_menu();
        }
    }
);

impl App {
    pub fn new(
        mtm: MainThreadMarker,
        shared: Arc<Shared>,
        startup_warning: Option<String>,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(AppIvars {
            shared,
            status_item: OnceCell::new(),
            menu: OnceCell::new(),
            dynamic: OnceCell::new(),
            serv: RefCell::new(None),
            secure: RefCell::new(None),
            secure_message: RefCell::new(None),
            message: RefCell::new(None),
            startup_warning: RefCell::new(startup_warning),
        });
        // SAFETY: NSObject 的 init 签名正确。
        unsafe { msg_send![super(this), init] }
    }

    fn install_status_item(&self) {
        let mtm = self.mtm();
        let status_item =
            NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);

        if let Some(button) = status_item.button(mtm) {
            match NSImage::imageWithSystemSymbolName_accessibilityDescription(
                ns_string!("doc.on.clipboard"),
                Some(&NSString::from_str(TITLE)),
            ) {
                Some(image) => {
                    // 模板图跟随菜单栏深浅色。
                    image.setTemplate(true);
                    button.setImage(Some(&image));
                }
                None => button.setTitle(ns_string!("⇄")),
            }
            button.setToolTip(Some(&NSString::from_str(TITLE)));
        }

        // 菜单只建一次：之后只改标题与勾选，不动结构。
        // 在 menuWillOpen 里 removeAllItems 再重建，AppKit 上并不可靠。
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        // SAFETY: App 实现了 NSMenuDelegate，`status_item` 在 App 生命周期内一直持有。
        menu.setDelegate(Some(ProtocolObject::from_ref(self)));

        let head = Self::disabled_item(mtm, "");
        let address = Self::item(mtm, "", TAG_COPY_ADDRESS, self);
        let code = Self::item(mtm, "", TAG_COPY_CODE, self);
        let last = Self::disabled_item(mtm, "");
        let send = Self::check_item(mtm, "允许手机读取本机剪贴板", TAG_TOGGLE_SEND, self);
        let legacy_toggle = Self::check_item(mtm, "启用旧版同步（v1）", TAG_V1_ENABLE, self);

        let secure_head = Self::disabled_item(mtm, "");
        let secure_toggle = Self::check_item(mtm, "启用加密同步（v2）", TAG_V2_ENABLE, self);
        let secure_pair = Self::item(mtm, "显示配对二维码…", TAG_V2_PAIR, self);
        let secure_send = Self::check_item(mtm, "电脑 → 手机", TAG_V2_SEND, self);
        let secure_receive = Self::check_item(mtm, "手机 → 电脑", TAG_V2_RECEIVE, self);
        let secure_devices = Self::item(mtm, "已配对设备", 0, self);
        for item in [
            &secure_head,
            &secure_toggle,
            &secure_pair,
            &secure_send,
            &secure_receive,
        ] {
            menu.addItem(item);
        }
        menu.addItem(&Self::item(mtm, "设置加密同步端口…", TAG_V2_PORT, self));
        menu.addItem(&secure_devices);
        menu.addItem(&NSMenuItem::separatorItem(mtm));

        for item in [&head, &legacy_toggle, &address, &code, &last] {
            menu.addItem(item);
        }
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&send);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        for (title, tag) in [
            ("重新生成配对码…", TAG_REGENERATE),
            ("设置配对码…", TAG_SET_CODE),
            ("设置端口…", TAG_SET_PORT),
        ] {
            menu.addItem(&Self::item(mtm, title, tag, self));
        }
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&Self::item(mtm, "连接方法与排查…", TAG_ABOUT, self));
        menu.addItem(&Self::item(mtm, "退出", TAG_QUIT, self));

        status_item.setMenu(Some(&menu));

        let _ = self.ivars().dynamic.set(Dynamic {
            head,
            address,
            code,
            last,
            send,
            legacy_toggle,
            secure_head,
            secure_toggle,
            secure_pair,
            secure_send,
            secure_receive,
            secure_devices,
        });
        let _ = self.ivars().status_item.set(status_item);
        let _ = self.ivars().menu.set(menu);
    }

    /// 只改标题与勾选状态。
    fn refresh_menu(&self) {
        let Some(dynamic) = self.ivars().dynamic.get() else {
            return;
        };
        let config = self.ivars().shared.config.get();

        let head = if !config.v1_enabled {
            "旧版同步（v1）已关闭".to_string()
        } else {
            match self.ivars().shared.listener_down() {
                Some(reason) => reason,
                None => match self.ivars().message.borrow().as_deref() {
                    Some(message) => message.to_string(),
                    None => format!("旧版同步（v1） · 端口 {}", config.port),
                },
            }
        };
        dynamic.head.setTitle(&NSString::from_str(&head));

        let address = self.address_text();
        dynamic
            .address
            .setTitle(&NSString::from_str(&format!("地址：{address}（点击复制）")));
        dynamic.code.setTitle(&NSString::from_str(&format!(
            "配对码：{}（点击复制）",
            config.pairing_code
        )));

        let last = match self.ivars().shared.last_event() {
            Some(event) => describe_event(&event),
            None => "上次同步：还没有".to_string(),
        };
        dynamic.last.setTitle(&NSString::from_str(&last));

        dynamic.send.setState(if config.send_enabled {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        let secure = self.ivars().secure.borrow();
        let secure_status = if let Some(service) = secure.as_ref() {
            match &service.discovery_error {
                Some(error) => format!("加密同步 · 端口 {} · {error}", service.port),
                None => format!("加密同步 · 端口 {}", service.port),
            }
        } else {
            self.ivars()
                .secure_message
                .borrow()
                .clone()
                .unwrap_or_else(|| "加密同步已关闭".to_string())
        };
        dynamic
            .secure_head
            .setTitle(&NSString::from_str(&secure_status));
        for (item, enabled) in [
            (&dynamic.legacy_toggle, config.v1_enabled),
            (&dynamic.secure_toggle, config.v2_enabled),
            (&dynamic.secure_send, config.v2_send_enabled),
            (&dynamic.secure_receive, config.v2_receive_enabled),
        ] {
            item.setState(if enabled {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            });
        }
        dynamic.secure_pair.setEnabled(secure.is_some());

        let devices = secure
            .as_ref()
            .map(|service| service.state.paired_devices())
            .unwrap_or_default();
        dynamic
            .secure_devices
            .setTitle(&NSString::from_str(&format!(
                "已配对设备（{}）",
                devices.len()
            )));
        let submenu = NSMenu::new(self.mtm());
        submenu.setAutoenablesItems(false);
        for (id, name, _) in devices {
            let item = Self::item(
                self.mtm(),
                &format!("解除与 {name} 的配对…"),
                TAG_V2_FORGET,
                self,
            );
            // SAFETY: NSString is retained by the menu item and read back with a checked cast.
            unsafe { item.setRepresentedObject(Some(&NSString::from_str(&id))) };
            submenu.addItem(&item);
        }
        dynamic.secure_devices.setSubmenu(Some(&submenu));
        dynamic
            .secure_devices
            .setEnabled(submenu.numberOfItems() > 0);
    }

    fn item(mtm: MainThreadMarker, title: &str, tag: isize, target: &Self) -> Retained<NSMenuItem> {
        // SAFETY: 标题是新构造的字符串，selector 是本类型上定义的方法。
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                Some(sel!(menuItemSelected:)),
                ns_string!(""),
            )
        };
        item.setTag(tag);
        Self::point_at(item, target)
    }

    fn check_item(
        mtm: MainThreadMarker,
        title: &str,
        tag: isize,
        target: &Self,
    ) -> Retained<NSMenuItem> {
        let item = Self::item(mtm, title, tag, target);
        item.setState(NSControlStateValueOff);
        item
    }

    fn point_at(item: Retained<NSMenuItem>, target: &Self) -> Retained<NSMenuItem> {
        // SAFETY: target 是本类型实例；菜单项只弱引用 target，App 由 AppKit 与 main 持有。
        let any: &AnyObject = unsafe { &*(target as *const Self).cast::<AnyObject>() };
        unsafe { item.setTarget(Some(any)) };
        item
    }

    fn disabled_item(mtm: MainThreadMarker, title: &str) -> Retained<NSMenuItem> {
        let item = NSMenuItem::new(mtm);
        item.setTitle(&NSString::from_str(title));
        item.setEnabled(false);
        item
    }

    fn address_text(&self) -> String {
        let port = self.ivars().shared.config.get().port;
        match cyime_clipboard_sync::net::primary_ipv4() {
            Some(ip) => format!("http://{ip}:{port}"),
            None => format!("http://<本机局域网地址>:{port}"),
        }
    }

    /// 复制到本机剪贴板，但打上 concealed 标记：自己的同步不会把它当成一次待推送的复制。
    fn copy_secret(&self, text: &str) {
        let _ = self.ivars().shared.write_secret(text);
    }

    fn toggle<F: FnOnce(&mut Config)>(&self, change: F) {
        if let Some(error) = self.ivars().shared.config.update(change) {
            *self.ivars().message.borrow_mut() = Some(error);
        }
    }

    fn regenerate_code(&self) {
        if !self.confirm(
            "重新生成配对码？",
            "手机上保存的旧配对码会立刻失效，需要重新填写。",
        ) {
            return;
        }
        let code = config::generate_code();
        if let Some(error) = self
            .ivars()
            .shared
            .config
            .update(|config| config.pairing_code = code)
        {
            *self.ivars().message.borrow_mut() = Some(error);
        }
    }

    fn edit_code(&self) {
        let current = self.ivars().shared.config.get().pairing_code;
        let Some(value) = self.prompt(
            "设置配对码",
            "16–128 个字符，不能含空格或控制字符；手机里填同一个。",
            &current,
        ) else {
            return;
        };
        let value = value.trim().to_string();
        if !config::is_valid_code(&value) {
            self.warn(
                "配对码不合要求",
                "需要 16–128 个字符，且不能含空格或控制字符。",
            );
            return;
        }
        if let Some(error) = self
            .ivars()
            .shared
            .config
            .update(|config| config.pairing_code = value)
        {
            *self.ivars().message.borrow_mut() = Some(error);
        }
    }

    fn edit_port(&self) {
        let current = self.ivars().shared.config.get().port.to_string();
        let Some(value) = self.prompt("设置端口", "1–65535；改完立即重启监听。", &current)
        else {
            return;
        };
        let Ok(port) = value.trim().parse::<u16>() else {
            self.warn("端口不合法", "请填 1–65535 之间的整数。");
            return;
        };
        if port == 0 {
            self.warn("端口不合法", "请填 1–65535 之间的整数。");
            return;
        }
        if port == self.ivars().shared.config.get().v2_port {
            self.warn("端口已保留", "请为旧版同步和加密同步设置不同的端口。");
            return;
        }
        if let Some(error) = self
            .ivars()
            .shared
            .config
            .update(|config| config.port = port)
        {
            *self.ivars().message.borrow_mut() = Some(error);
        }
        self.restart_server();
    }

    fn prompt(&self, title: &str, hint: &str, current: &str) -> Option<String> {
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(hint));

        let field = NSTextField::textFieldWithString(&NSString::from_str(current), mtm);
        field.setFrame(objc2_foundation::NSRect::new(
            objc2_foundation::NSPoint::new(0.0, 0.0),
            objc2_foundation::NSSize::new(280.0, 24.0),
        ));
        alert.setAccessoryView(Some(&field));

        alert.addButtonWithTitle(ns_string!("确定"));
        alert.addButtonWithTitle(ns_string!("取消"));
        if alert.runModal() != NSAlertFirstButtonReturn {
            return None;
        }
        Some(field.stringValue().to_string())
    }

    fn confirm(&self, title: &str, hint: &str) -> bool {
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(hint));
        alert.addButtonWithTitle(ns_string!("确定"));
        alert.addButtonWithTitle(ns_string!("取消"));
        alert.runModal() == NSAlertFirstButtonReturn
    }

    fn warn(&self, title: &str, hint: &str) {
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(hint));
        alert.addButtonWithTitle(ns_string!("好"));
        alert.runModal();
    }

    fn show_about(&self) {
        let config = self.ivars().shared.config.get();
        let text = format!(
            "手机端：CyIME → 剪贴板同步 → 选「CyIME Windows 剪贴板同步」\n\
             地址：{}\n\
             配对码：{}\n\n\
             只同步文字，最多 64 KiB。密码管理器标记的内容、图片、文件不同步。\n\
             手机只在键盘显示时约每 2 秒拉一次电脑剪贴板。\n\n\
             配置文件：{}\n\
             连不上先看电脑的防火墙是否放行，以及手机和电脑是否在同一局域网。",
            self.address_text(),
            config.pairing_code,
            config::config_path().display()
        );
        self.warn("连接方法", &text);
    }

    fn restart_secure(&self) {
        self.ivars().secure.borrow_mut().take();
        let config = self.ivars().shared.config.get();
        let mut message = self.ivars().secure_message.borrow_mut();
        *message = None;
        if config.v2_enabled {
            match SecureSync::start(&config, self.ivars().shared.clipboard()) {
                Ok(service) => *self.ivars().secure.borrow_mut() = Some(service),
                Err(error) => *message = Some(format!("加密同步启动失败：{error}")),
            }
        }
    }

    fn toggle_secure(&self) {
        let config = self.ivars().shared.config.get();
        if let Err(error) = self
            .ivars()
            .shared
            .config
            .update_saved(|next| next.v2_enabled = !config.v2_enabled)
        {
            self.warn("无法保存加密同步设置", &error);
            return;
        }
        self.restart_secure();
    }

    fn toggle_legacy(&self) {
        let enabled = self.ivars().shared.config.get().v1_enabled;
        if let Err(error) = self
            .ivars()
            .shared
            .config
            .update_saved(|next| next.v1_enabled = !enabled)
        {
            self.warn("无法保存旧版同步设置", &error);
            return;
        }
        self.restart_server();
    }

    fn toggle_secure_direction(&self, send: bool) {
        let result = self.ivars().shared.config.update_saved(|config| {
            if send {
                config.v2_send_enabled = !config.v2_send_enabled;
            } else {
                config.v2_receive_enabled = !config.v2_receive_enabled;
            }
        });
        if let Err(error) = result {
            self.warn("无法保存同步方向", &error);
            return;
        }
        if let Some(service) = self.ivars().secure.borrow().as_ref() {
            let config = self.ivars().shared.config.get();
            service
                .directions
                .send
                .store(config.v2_send_enabled, Ordering::SeqCst);
            service
                .directions
                .receive
                .store(config.v2_receive_enabled, Ordering::SeqCst);
        }
    }

    fn edit_secure_port(&self) {
        let config = self.ivars().shared.config.get();
        let Some(value) = self.prompt(
            "设置加密同步端口",
            "请输入 1–65535 之间的独立端口。修改后请在手机上重新扫码连接。",
            &config.v2_port.to_string(),
        ) else {
            return;
        };
        let Ok(port) = value.trim().parse::<u16>() else {
            self.warn("端口不合法", "请填 1–65535 之间的整数。");
            return;
        };
        if port == 0 || port == config.port {
            self.warn(
                "端口不合法",
                "请填 1–65535 之间的整数，并避开旧版同步端口。",
            );
            return;
        }
        if let Err(error) = self
            .ivars()
            .shared
            .config
            .update_saved(|config| config.v2_port = port)
        {
            self.warn("无法保存端口", &error);
            return;
        }
        self.restart_secure();
    }

    fn show_qr(&self) {
        let secure = self.ivars().secure.borrow();
        let Some(service) = secure.as_ref() else {
            return;
        };
        let state = Arc::clone(&service.state);
        let offer = service.open_offer();
        drop(secure);
        let Some(uri) = offer else {
            self.warn(
                "无法生成配对二维码",
                "请让 Mac 和手机连到同一局域网，再试一次。",
            );
            return;
        };
        let Some(image) = macos_v2::qr_image(&uri) else {
            state.close_offer();
            self.warn("无法显示配对二维码", "请关闭后重新打开配对窗口。");
            return;
        };
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(ns_string!("扫描二维码连接这台 Mac"));
        alert.setInformativeText(ns_string!(
            "在手机 CyIME 的剪贴板同步页面选择「扫码连接」。二维码 2 分钟内有效。"
        ));
        let view = NSImageView::imageViewWithImage(&image, mtm);
        view.setFrameSize(image.size());
        alert.setAccessoryView(Some(&view));
        alert.addButtonWithTitle(ns_string!("关闭"));
        alert.runModal();
        state.close_offer();
    }

    fn forget_device(&self, sender: &NSMenuItem) {
        let Some(id) = sender
            .representedObject()
            .and_then(|value| value.downcast::<NSString>().ok())
        else {
            return;
        };
        let Some(state) = self
            .ivars()
            .secure
            .borrow()
            .as_ref()
            .map(|service| Arc::clone(&service.state))
        else {
            return;
        };
        let id = id.to_string();
        let Some((_, name, _)) = state
            .paired_devices()
            .into_iter()
            .find(|(client_id, _, _)| *client_id == id)
        else {
            return;
        };
        if self.confirm(
            &format!("解除与 {name} 的配对？"),
            "这台设备需要重新扫码才能同步。",
        ) {
            if let Err(error) = state.forget_device(&id) {
                self.warn("无法解除配对", &error);
            }
        }
    }

    fn restart_server(&self) {
        self.stop_server();
        let config = self.ivars().shared.config.get();
        if !config.v1_enabled {
            *self.ivars().message.borrow_mut() = None;
            return;
        }
        let port = config.port;
        match server::start(port, Arc::clone(&self.ivars().shared)) {
            Ok(server) => {
                *self.ivars().serv.borrow_mut() = Some(server);
                *self.ivars().message.borrow_mut() = None;
            }
            Err(error) => *self.ivars().message.borrow_mut() = Some(error),
        }
    }

    fn stop_server(&self) {
        if let Some(server) = self.ivars().serv.borrow_mut().take() {
            server.stop();
        }
    }
}

fn describe_event(event: &SyncEvent) -> String {
    format!(
        "上次同步：{} · {} · {} 字节",
        cyime_clipboard_sync::net::format_time(event.at),
        event.direction.label(),
        event.bytes
    )
}
