//! NSPasteboard 后端：只在 changeCount 变了才真读内容，避免触发系统的粘贴提示。
//!
//! 四条不变式，任何一条破了都会让敏感内容漏出去或让缓存说谎：
//! 1. 类型检查、类型列表和文本必须来自**同一版**剪贴板内容（读前读后各取一次 changeCount）。
//! 2. 写入后缓存里的文本，必须以剪贴板真实内容为准，不假定“写成功就等于可同步”。
//! 3. 带敏感标记的写入一律缓存成不可同步（None）；标记没打上就不算写成功，
//!    并且要把那条未标记的明文从剪贴板上撤掉——撤的判定用 changeCount，不用文本相等
//!    （别的应用可能写入内容相同但属于它的另一条）。
//! 4. 「检查版本」与「写入」必须在同一次调用里完成，中间不插任何可能改变认知的读。
//!
//! 版本号怎么变由 `cyime_clipboard_sync::cache::CacheView` 管：读失败时它不会前进，
//! 这一点在 lib 里有单测覆盖。

use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
use objc2_foundation::NSString;

use cyime_clipboard_sync::cache::CacheView;
use cyime_clipboard_sync::clipboard_types::{has_concealed_marker, is_syncable_types, CONCEALED};
use cyime_clipboard_sync::server::{ClipboardPort, WriteOutcome};

fn type_list(pasteboard: &NSPasteboard) -> Vec<String> {
    match pasteboard.types() {
        Some(types) => types.iter().map(|name| name.to_string()).collect(),
        None => Vec::new(),
    }
}

fn string_of(pasteboard: &NSPasteboard) -> Option<String> {
    pasteboard
        .stringForType(unsafe { NSPasteboardTypeString })
        .map(|value| value.to_string())
}

/// 系统剪贴板，带 changeCount 缓存：序号没变就不重复读内容。
pub struct MacClipboard {
    view: CacheView,
    #[cfg(test)]
    pasteboard_name: Option<String>,
}

impl MacClipboard {
    pub fn new() -> Self {
        Self {
            view: CacheView::new(),
            #[cfg(test)]
            pasteboard_name: None,
        }
    }

    #[cfg(test)]
    pub fn with_test_pasteboard(pasteboard: &NSPasteboard) -> Self {
        Self {
            pasteboard_name: Some(pasteboard.name().to_string()),
            ..Self::new()
        }
    }

    fn pasteboard(&self) -> objc2::rc::Retained<NSPasteboard> {
        #[cfg(test)]
        if let Some(name) = &self.pasteboard_name {
            return NSPasteboard::pasteboardWithName(&NSString::from_str(name));
        }
        NSPasteboard::generalPasteboard()
    }

    /// 按剪贴板当前真实内容刷新缓存。
    ///
    /// 带敏感标记的内容一律记成“不可同步”（None），不保留明文——否则下一次 GET
    /// 会命中缓存、跳过类型过滤，把敏感内容发出去。
    fn store_from(&mut self, pasteboard: &NSPasteboard) {
        let before = pasteboard.changeCount();
        let types = type_list(pasteboard);
        let text = if is_syncable_types(&types) {
            string_of(pasteboard)
        } else {
            None
        };

        let after = pasteboard.changeCount();
        if after != before {
            // 读到一半内容变了：这次快照不可信。
            // `reject()` 不会前进版本号——前进就等于把别人的新版本认作自己的基线。
            self.view.reject();
            return;
        }
        self.view.accept(after as u64, text);
    }

    /// 写入并回读确认。`concealed` 时还要确认标记真的打上了。
    fn apply(&mut self, text: &str, concealed: bool) -> WriteOutcome {
        let pasteboard = self.pasteboard();

        // 写入会清空原有内容，先留一份（缓存里的就是操作前的内容），失败时尽量放回去。
        let backup = self.view.text().map(str::to_string);

        pasteboard.clearContents();
        // 这一版是我们写的：changeCount 停在它上面。失败清理时用它判断归属，
        // 而不是比较文本——别的应用可能写入内容相同但属于它的另一条。
        let our_version = pasteboard.changeCount();

        let value = NSString::from_str(text);
        let mut ok = pasteboard.setString_forType(&value, unsafe { NSPasteboardTypeString });

        if ok && concealed {
            // 空字符串的声明本身就是信号；读取方只看类型在不在。
            let marker = NSString::from_str(CONCEALED);
            let empty = NSString::from_str("");
            let _ = pasteboard.setString_forType(&empty, &marker);
            // 不信返回值，直接看剪贴板上的真实类型。
            if !has_concealed_marker(&type_list(&pasteboard)) {
                ok = false;
            }
        }

        if !ok {
            // 只有当剪贴板还停在我们刚写的那一版时才撤：版本没被推过，才能确定是自己写的。
            // 不读文本，也就不依赖内容能不能读出来（未标记的明文可能仍在任何类型下）。
            if pasteboard.changeCount() == our_version {
                pasteboard.clearContents();
                if let Some(backup) = backup {
                    let value = NSString::from_str(&backup);
                    let _ =
                        pasteboard.setString_forType(&value, unsafe { NSPasteboardTypeString });
                }
            }
            self.store_from(&pasteboard);
            return WriteOutcome::Failed;
        }

        self.store_from(&pasteboard);

        if concealed {
            // store_from 已把它记成不可同步；标记成功即视为写入成功。
            return WriteOutcome::Written;
        }
        // 回读必须就是我们写的那条：否则说明没落下、或刚被别人抢走了，不能回 200 骗客户端。
        if self.view.text() == Some(text) {
            WriteOutcome::Written
        } else {
            WriteOutcome::Failed
        }
    }
}

impl Default for MacClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardPort for MacClipboard {
    fn read(&mut self) -> Option<String> {
        let pasteboard = self.pasteboard();
        let count = pasteboard.changeCount() as u64;
        if !self.view.is_primed() || count != self.view.version() {
            self.store_from(&pasteboard);
        }
        self.view.text().map(str::to_string)
    }

    fn current(&self) -> Option<String> {
        self.view.text().map(str::to_string)
    }

    fn generation(&self) -> u64 {
        self.view.version()
    }

    fn poll_generation(&self) -> u64 {
        objc2::rc::autoreleasepool(|_| self.pasteboard().changeCount() as u64)
    }

    fn write_if_unchanged(&mut self, expected: u64, text: &str) -> WriteOutcome {
        let pasteboard = self.pasteboard();
        let now = pasteboard.changeCount() as u64;

        // 先问系统一次：缓存里的序号可能是旧的，只拿它比会把别人刚复制的内容当成没变。
        if now != expected {
            // 发现冲突：内容作废、版本不前进（同 `reject` 的理由，交给下一次读重建）。
            self.view.reject();
            return WriteOutcome::Conflict;
        }

        // 版本一致，缓存内容可信。
        if self.view.text() == Some(text) {
            return WriteOutcome::AlreadySame;
        }
        self.apply(text, false)
    }

    fn write_secret(&mut self, text: &str) -> bool {
        self.apply(text, true) == WriteOutcome::Written
    }
}
