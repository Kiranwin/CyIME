//! 剪贴板条目的先后顺序。与安卓端 `ClipboardClock.kt` 同一套规则。
//!
//! 每条剪贴板带一个毫秒序号（`stamp`）：本机复制的用复制时间，收到别人的沿用发出方的序号。
//! 收到的只有在比手头这条新时才写进剪贴板，并且不再转发，所以几台设备之间不会来回推。
//!
//! 时间用的是 epoch 毫秒（和设备无关）。安卓端用 `System.currentTimeMillis()`，
//! 这里用 `SystemTime::now()`，两者都是 epoch 毫秒，可以直接比较。

use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    hash: String,
    stamp: u64,
    received: bool,
}

#[derive(Debug, Default, Clone)]
pub struct Clock {
    current: Option<Entry>,
    last: u64,
}

/// epoch 毫秒。取不到时间时退回 0，由调用方的单调推进兜住。
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl Clock {
    pub fn new() -> Self {
        Self::default()
    }

    /// 一个新序号，永远不小于已经见过的任何一个。
    fn next(&mut self) -> u64 {
        let value = now_ms().max(self.last.saturating_add(1));
        self.last = value;
        value
    }

    /// 本机剪贴板现在是哪条。
    ///
    /// 刚收到的那条沿用发出方的序号；其余算本机复制，按 `copied_at`（0 表示不知道）排序。
    ///
    /// 复制时间会被抬到不小于已知最大序号：同一毫秒内连续两次复制、或系统时间回拨，
    /// 都不会让序号倒退或撞车——否则对端会比较后把新内容当旧的忽略掉。
    pub fn note_local(&mut self, hash: &str, copied_at: u64) -> u64 {
        if let Some(current) = &self.current {
            if current.hash == hash {
                return current.stamp;
            }
        }
        let base = if copied_at > 0 { copied_at } else { now_ms() };
        let stamp = base.max(self.last.saturating_add(1));
        self.last = stamp;
        self.current = Some(Entry {
            hash: hash.to_string(),
            stamp,
            received: false,
        });
        stamp
    }

    pub fn stamp_of(&self, hash: &str) -> Option<u64> {
        self.current
            .as_ref()
            .filter(|entry| entry.hash == hash)
            .map(|entry| entry.stamp)
    }

    pub fn clear_current(&mut self) {
        self.current = None;
    }

    pub fn is_current(&self, hash: &str) -> bool {
        self.current
            .as_ref()
            .is_some_and(|entry| entry.hash == hash)
    }

    /// 这条是从别的设备收到的：不再转发。
    pub fn is_received(&self, hash: &str) -> bool {
        self.current
            .as_ref()
            .is_some_and(|entry| entry.hash == hash && entry.received)
    }

    /// 别的设备送来 `hash`（`stamp` 为 0 表示旧版对端没有序号）。
    ///
    /// 返回 true 表示它比本机手头这条新、应该写进剪贴板；false 表示忽略。
    pub fn accept(&mut self, hash: &str, stamp: u64) -> bool {
        if let Some(held) = &self.current {
            if held.hash == hash {
                // 同一条内容，序号可能因为对方的复制时间更晚而变大。
                if stamp > held.stamp {
                    self.current = Some(Entry {
                        hash: hash.to_string(),
                        stamp,
                        received: held.received,
                    });
                }
                self.last = self.last.max(stamp);
                return false;
            }
        }
        let order = if stamp > 0 { stamp } else { self.next() };
        if let Some(held) = &self.current {
            if order <= held.stamp {
                return false;
            }
        }
        self.last = self.last.max(order);
        self.current = Some(Entry {
            hash: hash.to_string(),
            stamp: order,
            received: true,
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_copy_returns_its_own_stamp() {
        let mut clock = Clock::new();
        let stamp = clock.note_local("a", 1_700_000_000_000);
        assert_eq!(stamp, 1_700_000_000_000);
        assert_eq!(clock.stamp_of("a"), Some(stamp));
        assert!(clock.is_current("a"));
        assert!(!clock.is_received("a"), "本机复制的不算收到");
    }

    #[test]
    fn note_local_is_idempotent_for_same_hash() {
        let mut clock = Clock::new();
        let first = clock.note_local("a", 1_000);
        let second = clock.note_local("a", 9_999);
        assert_eq!(first, second, "同一条内容重复上报不应改序号");
    }

    #[test]
    fn copied_at_zero_still_produces_increasing_stamps() {
        let mut clock = Clock::new();
        let a = clock.note_local("a", 0);
        let b = clock.note_local("b", 0);
        assert!(b > a, "没有复制时间也要单调递增");
    }

    #[test]
    fn accepting_newer_remote_item() {
        let mut clock = Clock::new();
        clock.note_local("local", 1_000);
        assert!(clock.accept("remote", 2_000));
        assert!(clock.is_received("remote"));
        assert!(!clock.is_current("local"));
    }

    #[test]
    fn rejecting_older_remote_item() {
        let mut clock = Clock::new();
        clock.note_local("local", 5_000);
        assert!(!clock.accept("older", 4_000), "比手头这条旧就不写");
        assert!(clock.is_current("local"));
    }

    #[test]
    fn same_hash_from_remote_never_rewrites() {
        let mut clock = Clock::new();
        clock.note_local("same", 1_000);
        assert!(!clock.accept("same", 1_500), "内容一样就不必再写");
        // 序号会被抬高（对方的复制时间更晚），但仍算本机那条。
        assert_eq!(clock.stamp_of("same"), Some(1_500));
        assert!(!clock.is_received("same"));
    }

    /// 两台设备来回推同一段内容时，第二次必须停住，否则会死循环。
    #[test]
    fn echo_from_remote_does_not_bounce_back() {
        let mut clock = Clock::new();
        clock.accept("text", 2_000);
        assert!(clock.is_received("text"), "收到的不再转发");

        // 对端把我们刚推给它的同一条又推回来。
        assert!(!clock.accept("text", 2_000));
        assert!(!clock.accept("text", 1_999));
        assert!(clock.is_current("text"));
    }

    #[test]
    fn stamp_zero_is_treated_as_fresh_remote_copy() {
        let mut clock = Clock::new();
        clock.note_local("local", 1_000);
        // 旧版对端不带序号：按“刚复制的”处理，但必须严格更新。
        assert!(clock.accept("legacy", 0));
        assert!(clock.is_current("legacy"));
    }

    #[test]
    fn monotonic_even_when_wall_clock_goes_backwards() {
        let mut clock = Clock::new();
        clock.note_local("future", 9_000_000_000_000);
        let next = clock.note_local("after", 1);
        assert!(
            next > 9_000_000_000_000,
            "系统时间回拨后序号仍要递增，否则排序会倒退"
        );
    }
}
