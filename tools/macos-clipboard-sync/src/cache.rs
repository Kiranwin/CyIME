//! 剪贴板缓存视图的最小状态机（平台无关）。
//!
//! 这里只有一件事，但它决定了 PUT 会不会覆盖别人的内容：
//! **快照读失败时，版本号绝不能前进。**
//!
//! 调用方（`handle_put`）会把 `version()` 当作写入基线。如果这里在“读到一半内容变了”
//! 之后把版本更新成观察到的那个新版本，调用方就会拿“别人的新内容”当自己的基线，
//! 随后的写入检查通过，把它覆盖掉。
//!
//! 所以两种状态必须分清：
//! - `accept(version, text)`：读到了稳定的一版，版本和内容一起更新。
//! - `reject()`：这次读不可信，内容作废，**版本留在旧值**，让任何写入检查都因版本不符而失败。

/// 缓存视图：只保存最近一次稳定快照。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CacheView {
    version: u64,
    text: Option<String>,
    primed: bool,
}

impl CacheView {
    pub fn new() -> Self {
        Self::default()
    }

    /// 已知的稳定版本号。未经 `accept` 时是初始值，不代表真实剪贴板。
    pub fn version(&self) -> u64 {
        self.version
    }

    /// 缓存里的文本；不可同步或未就绪时为 None。
    pub fn text(&self) -> Option<&str> {
        self.text.as_deref()
    }

    /// 缓存是否代表真实状态。
    pub fn is_primed(&self) -> bool {
        self.primed
    }

    /// 记下一份可信快照。`text` 为 None 表示“这一版没有可同步的文本”。
    pub fn accept(&mut self, version: u64, text: Option<String>) {
        self.version = version;
        self.text = text;
        self.primed = true;
    }

    /// 这次读不可信：内容作废，版本不前进。见模块文档。
    pub fn reject(&mut self) {
        self.text = None;
        self.primed = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_records_version_and_text() {
        let mut view = CacheView::new();
        view.accept(7, Some("内容".into()));
        assert_eq!(view.version(), 7);
        assert_eq!(view.text(), Some("内容"));
        assert!(view.is_primed());
    }

    #[test]
    fn accept_none_means_nothing_syncable_but_still_primed() {
        let mut view = CacheView::new();
        view.accept(3, None);
        assert_eq!(view.version(), 3);
        assert_eq!(view.text(), None);
        assert!(view.is_primed(), "稳定的“没有可同步内容”也算读到了");
    }

    /// 这条是 PUT 不覆盖别人内容的前提：读失败不能把版本推上去。
    #[test]
    fn reject_keeps_old_version_so_writes_conflict() {
        let mut view = CacheView::new();
        view.accept(5, Some("旧的".into()));

        // 读的时候发现系统已经变成 6（别人复制了新内容）。
        view.reject();

        assert_eq!(view.text(), None, "内容作废");
        assert!(!view.is_primed(), "不能再声称代表真实状态");
        assert_eq!(view.version(), 5, "版本必须留在旧值");
        assert_ne!(
            view.version(),
            6,
            "若前进到观测到的新版本，调用方会把它当基线并覆盖那条新内容"
        );
    }

    /// 失败后重新读成功，版本才追上。
    #[test]
    fn later_successful_read_catches_up() {
        let mut view = CacheView::new();
        view.accept(5, Some("旧的".into()));
        view.reject();
        view.accept(6, Some("别人复制的".into()));

        assert_eq!(view.version(), 6);
        assert_eq!(view.text(), Some("别人复制的"));
        assert!(view.is_primed());
    }
}
