//! 向手机推送：电脑复制了新内容时，主动推给登记过的设备。
//!
//! 手机端在 `POST /api/peer` 里把自己的监听端口和证书指纹交给我们，我们按指纹固定它，
//! 用 Bearer 令牌 PUT `/api/clipboard`。失败按手机端同一套节奏重试（0 / 30 秒 / 2 分钟 / 10 分钟），
//! 之后不再重试——等对方下次上线自己来拉。

use std::io::Write;
use std::net::ToSocketAddrs;
use std::time::Duration;

use serde_json::Value;

use super::http;
use super::tls;
use super::PushTarget;

/// 与手机端 `PUSH_RETRIES` 一致的等待节奏（毫秒）。
pub const PUSH_RETRY_DELAYS_MS: [u64; 4] = [0, 30_000, 120_000, 600_000];

/// 推一次。返回 HTTP 状态码；连不上或握手失败返回 Err。
pub fn push_profile(target: &PushTarget, profile: &Value) -> Result<u16, String> {
    let origin = target.origin.trim_end_matches('/');
    let port = tls::port_of(origin).ok_or_else(|| "对端地址里没有端口".to_string())?;
    let server_name = tls::server_name_for(origin)?;
    // 注意这里要的是**不带端口**的主机；拿整段 origin 去解析会变成域名查找。
    let host = tls::host_of(origin).ok_or_else(|| "对端地址里没有主机".to_string())?;

    let address = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|error| format!("无法解析对端地址：{error}"))?
        .next()
        .ok_or_else(|| "对端地址没有可用结果".to_string())?;

    let config = tls::client_config(&target.fingerprint);
    let mut connection =
        rustls::ClientConnection::new(config, server_name).map_err(|e| e.to_string())?;
    let mut socket = std::net::TcpStream::connect_timeout(&address, Duration::from_secs(4))
        .map_err(|error| format!("连不上手机：{error}"))?;
    socket
        .set_read_timeout(Some(Duration::from_secs(4)))
        .map_err(|e| e.to_string())?;
    socket
        .set_write_timeout(Some(Duration::from_secs(4)))
        .map_err(|e| e.to_string())?;

    connection
        .complete_io(&mut socket)
        .map_err(|error| format!("和手机握手失败：{error}"))?;

    let body = profile.to_string().into_bytes();
    let head = format!(
        "PUT /api/clipboard HTTP/1.1\r\n\
         Host: {}:{}\r\n\
         Authorization: Bearer {}\r\n\
         Accept: application/json\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        host,
        port,
        target.token,
        body.len()
    );

    {
        // 一次请求一次响应：用 Stream 包一层就够，不需要传潠的双向适配。
        let mut tls_stream = rustls::Stream::new(&mut connection, &mut socket);
        tls_stream
            .write_all(head.as_bytes())
            .and_then(|_| tls_stream.write_all(&body))
            .and_then(|_| tls_stream.flush())
            .map_err(|error| format!("发送失败：{error}"))?;

        let mut reader = std::io::BufReader::new(&mut tls_stream);
        let response = http::read_response(&mut reader)
            .map_err(|error| format!("读取手机响应失败：{error}"))?;
        Ok(response.status)
    }
}

/// 按节奏重试。`sleep` 由调用方注入，测试里可以传空实现。返回值表示最终是否成功。
pub fn push_with_schedule<F: FnMut(u64)>(
    target: &PushTarget,
    profile: &Value,
    mut sleep: F,
) -> bool {
    for delay in PUSH_RETRY_DELAYS_MS {
        if delay > 0 {
            sleep(delay);
        }
        match push_profile(target, profile) {
            Ok(200) => return true,
            // 401/403/413 这类重试也没用：直接放弃。
            Ok(status) if is_permanent_failure(status) => return false,
            _ => continue,
        }
    }
    false
}

pub fn is_permanent_failure(status: u16) -> bool {
    matches!(status, 400 | 401 | 403 | 413 | 415)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_matches_the_phone_side() {
        // 与 WindowsSecureTransport.PUSH_RETRIES 一致：0 / 30 秒 / 2 分钟 / 10 分钟。
        assert_eq!(PUSH_RETRY_DELAYS_MS, [0, 30_000, 120_000, 600_000]);
    }

    #[test]
    fn bad_origin_is_reported_without_connecting() {
        let target = PushTarget {
            device_id: "11111111-2222-3333-4444-555555555555".into(),
            origin: "https://192.168.1.5".into(), // 缺端口
            fingerprint: "ab".repeat(32),
            token: "a".repeat(43),
        };
        assert!(push_profile(&target, &serde_json::json!({})).is_err());
    }
}
