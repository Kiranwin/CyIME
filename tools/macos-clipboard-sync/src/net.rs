//! 局域网地址与时间文案。

use std::time::{SystemTime, UNIX_EPOCH};

/// 本机首个非回环 IPv4 地址，用来拼给手机填的地址。
pub fn primary_ipv4() -> Option<String> {
    let mut addresses = ipv4_addresses();
    // 优先 192.168/10./172.16-31 这类常见家用网段，其余作为备选。
    addresses.sort_by_key(|address| (!address.starts_with("192.168.")
        && !address.starts_with("10.")
        && !is_private_172(address)) as u8);
    addresses.into_iter().next()
}

fn is_private_172(address: &str) -> bool {
    let mut parts = address.split('.');
    parts.next() == Some("172")
        && parts
            .next()
            .and_then(|part| part.parse::<u8>().ok())
            .is_some_and(|second| (16..=31).contains(&second))
}

/// 遍历网卡取 IPv4。跳过回环、链路本地和虚拟网卡。
pub fn ipv4_addresses() -> Vec<String> {
    use libc::{freeifaddrs, getifaddrs, ifaddrs, AF_INET};

    let mut result = Vec::new();
    let mut head: *mut ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs 成功时把链表头写进 head，失败时返回非零。
    if unsafe { getifaddrs(&mut head) } != 0 {
        return result;
    }

    let mut cursor = head;
    while !cursor.is_null() {
        // SAFETY: cursor 来自 getifaddrs 的链表，非空期间始终有效。
        let entry = unsafe { &*cursor };
        let name = if entry.ifa_name.is_null() {
            String::new()
        } else {
            // SAFETY: ifa_name 是 NUL 结尾的 C 字符串。
            unsafe { std::ffi::CStr::from_ptr(entry.ifa_name) }
                .to_string_lossy()
                .into_owned()
        };

        if !entry.ifa_addr.is_null() && !name.starts_with("lo") {
            // SAFETY: ifa_addr 非空，sa_family 是 sockaddr 的首个字段。
            let family = unsafe { (*entry.ifa_addr).sa_family } as i32;
            if family == AF_INET {
                // SAFETY: family == AF_INET 时该指针实际是 sockaddr_in。
                let sockaddr = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
                let octets = sockaddr.sin_addr.s_addr.to_ne_bytes();
                let address = format!("{}.{}.{}.{}", octets[0], octets[1], octets[2], octets[3]);
                if !address.starts_with("127.") && !address.starts_with("169.254.") {
                    result.push(address);
                }
            }
        }
        cursor = entry.ifa_next;
    }

    // SAFETY: head 由 getifaddrs 分配。
    unsafe { freeifaddrs(head) };
    result.sort();
    result.dedup();
    result
}

/// `12:34:56` 形式的本地时间。自己算，不引入额外依赖。
pub fn format_time(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let day_seconds = seconds % 86_400;
    format!(
        "{:02}:{:02}:{:02}",
        day_seconds / 3600,
        (day_seconds % 3600) / 60,
        day_seconds % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_midnight_and_noon() {
        assert_eq!(format_time(UNIX_EPOCH), "00:00:00");
        assert_eq!(format_time(UNIX_EPOCH + std::time::Duration::from_secs(43_200)), "12:00:00");
        assert_eq!(
            format_time(UNIX_EPOCH + std::time::Duration::from_secs(86_399)),
            "23:59:59"
        );
    }

    #[test]
    fn private_172_detection() {
        assert!(is_private_172("172.16.0.1"));
        assert!(is_private_172("172.31.255.255"));
        assert!(!is_private_172("172.15.0.1"));
        assert!(!is_private_172("172.32.0.1"));
        assert!(!is_private_172("192.168.1.1"));
    }
}
