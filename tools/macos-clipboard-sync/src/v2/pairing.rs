//! v2 配对：二维码内容、配对请求与响应。
//!
//! 契约来自安卓端 `WindowsPairingProtocol.kt`（解析与校验）和 `DeviceHost.kt`（服务端应答）。
//! 这里只做纯数据层：不碰网络、不碰证书，方便在任意平台单测。

use std::net::IpAddr;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde_json::{json, Map, Value};

/// QR 里承载的那个 JSON 上限（安卓端 `offer()` 会拒掉更长的）。
pub const MAX_OFFER_BYTES: usize = 4096;
/// 令牌与密钥都是 32 字节的 base64url 无填充，正好 43 个字符。
pub const TOKEN_LEN: usize = 43;
/// 端点最多带几个（安卓端限制 1..=8）。
pub const MAX_ENDPOINTS: usize = 8;

/// 一次配对窗口：电脑显示二维码，手机扫。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// 电脑自己的设备 id（UUID）。配对成功后手机把它当作 peer.id。
    pub server_id: String,
    /// 显示名，≤64 字符。
    pub name: String,
    /// `https://<ip>:<port>` 形式的候选地址，至少一个。
    pub endpoints: Vec<String>,
    /// 服务端证书的 SHA-256（DER，小写 hex）。手机只认这一张。
    pub certificate_sha256: String,
    /// 这次配对窗口的 id（UUID）。
    pub pairing_id: String,
    /// 本次窗口的一次性密钥（43 字符 base64url）。
    pub secret: String,
    /// 过期时间，epoch 秒。
    pub expires_at: u64,
}

/// 生成一个 32 字节随机值的 base64url 表示（43 字符）。
pub fn random_token() -> String {
    let mut raw = [0u8; 32];
    if getrandom::getrandom(&mut raw).is_err() {
        // 系统随机源不可用时不静默降级成可预测的值：宁可直接失败。
        panic!("系统随机源不可用，无法生成配对凭据");
    }
    URL_SAFE_NO_PAD.encode(raw)
}

pub fn is_valid_token(value: &str) -> bool {
    value.len() == TOKEN_LEN
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn is_valid_fingerprint(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn is_valid_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        let expect_dash = matches!(index, 8 | 13 | 18 | 23);
        if expect_dash {
            if *byte != b'-' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// 与安卓端 `localOrigin` 同一套判定：只收 https + 字面 IP + 站点本地地址。
///
/// 拒绝 DNS 名是有意的——否则一台能改 DNS 的机器可以把手机引到别处。
pub fn is_local_origin(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    if rest.is_empty() || rest.contains(['?', '#', '@', '/']) {
        return false;
    }
    // IPv6 字面量用 [..]:port 包起来。
    let (host, port) = if let Some(after) = rest.strip_prefix('[') {
        let Some((host, tail)) = after.split_once(']') else {
            return false;
        };
        let Some(port) = tail.strip_prefix(':') else {
            return false;
        };
        (host, port)
    } else {
        let Some((host, port)) = rest.rsplit_once(':') else {
            return false;
        };
        (host, port)
    };

    let Ok(port) = port.parse::<u16>() else {
        return false;
    };
    if port == 0 {
        return false;
    }

    let Ok(address) = host.parse::<IpAddr>() else {
        return false;
    };
    match address {
        IpAddr::V4(v4) => v4.is_loopback() || is_site_local_v4(v4),
        IpAddr::V6(v6) => v6.is_loopback() || is_unique_local_v6(v6) || is_link_local_v6(v6),
    }
}

fn is_site_local_v4(address: std::net::Ipv4Addr) -> bool {
    let [a, b, _, _] = address.octets();
    a == 10
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 169 && b == 254)
}

fn is_unique_local_v6(address: std::net::Ipv6Addr) -> bool {
    (address.segments()[0] & 0xfe00) == 0xfc00
}

fn is_link_local_v6(address: std::net::Ipv6Addr) -> bool {
    (address.segments()[0] & 0xffc0) == 0xfe80
}

/// 控制字符一律剔掉，再截到 64 字符（与安卓端一致）。
fn sanitize_name(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_string()
}

impl Offer {
    /// 手机扫码后解析的那段文本。
    pub fn to_uri(&self) -> String {
        let mut map = Map::new();
        map.insert("v".into(), json!(2));
        map.insert("server_id".into(), json!(self.server_id));
        map.insert("name".into(), json!(self.name));
        map.insert("endpoints".into(), json!(self.endpoints));
        map.insert("certificate_sha256".into(), json!(self.certificate_sha256));
        map.insert("pairing_id".into(), json!(self.pairing_id));
        map.insert("secret".into(), json!(self.secret));
        map.insert("expires_at".into(), json!(self.expires_at));
        let json = Value::Object(map).to_string();
        format!("cyime://pair?v=2&data={}", URL_SAFE_NO_PAD.encode(json))
    }

    /// 自检：上传给自己之前确认手机那边会接受。
    pub fn validate(&self) -> Result<(), &'static str> {
        if !is_valid_uuid(&self.server_id) {
            return Err("server_id 不是 UUID");
        }
        if !is_valid_uuid(&self.pairing_id) {
            return Err("pairing_id 不是 UUID");
        }
        if !is_valid_fingerprint(&self.certificate_sha256) {
            return Err("证书指纹格式不对");
        }
        if !is_valid_token(&self.secret) {
            return Err("配对密钥格式不对");
        }
        if self.name.chars().count() > 64 {
            return Err("名字超过 64 字符");
        }
        if self.endpoints.is_empty() || self.endpoints.len() > MAX_ENDPOINTS {
            return Err("端点数量不对");
        }
        if self.endpoints.iter().any(|e| !is_local_origin(e)) {
            return Err("端点必须是本机局域网地址");
        }
        if self.to_uri().len() > MAX_OFFER_BYTES * 2 {
            return Err("二维码内容过长");
        }
        Ok(())
    }
}

/// 手机发来的配对请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairRequest {
    pub pairing_id: String,
    pub secret: String,
    pub client_id: String,
    pub client_name: String,
}

impl PairRequest {
    pub fn parse(body: &Value) -> Result<Self, &'static str> {
        let object = body.as_object().ok_or("请求体不是对象")?;
        if object.get("v").and_then(Value::as_i64) != Some(2) {
            return Err("协议版本不是 2");
        }
        let pairing_id = object
            .get("pairing_id")
            .and_then(Value::as_str)
            .ok_or("缺少 pairing_id")?;
        if !is_valid_uuid(pairing_id) {
            return Err("pairing_id 不是 UUID");
        }
        let secret = object
            .get("secret")
            .and_then(Value::as_str)
            .ok_or("缺少 secret")?;
        if !is_valid_token(secret) {
            return Err("secret 格式不对");
        }
        let client_id = object
            .get("client_id")
            .and_then(Value::as_str)
            .ok_or("缺少 client_id")?;
        if !is_valid_uuid(client_id) {
            return Err("client_id 不是 UUID");
        }
        let client_name = sanitize_name(object.get("client_name").and_then(Value::as_str).unwrap_or(""));
        Ok(Self {
            pairing_id: pairing_id.to_string(),
            secret: secret.to_string(),
            client_id: client_id.to_string(),
            client_name: if client_name.is_empty() {
                "CyIME 设备".to_string()
            } else {
                client_name
            },
        })
    }
}

/// 配对成功的应答。手机端 `WindowsPairingProtocol.received` 会逐条核对这些：
/// `v==2`、`server_id` 与二维码里的一致、`device_id` 是 UUID、`access_token` 是 43 字符。
pub fn pair_response(server_id: &str, server_name: &str, device_id: &str, token: &str) -> Value {
    json!({
        "v": 2,
        "server_id": server_id,
        "server_name": server_name,
        "device_id": device_id,
        "access_token": token,
    })
}

/// 定长比较，避免按字节提前返回。
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer() -> Offer {
        Offer {
            server_id: "11111111-2222-3333-4444-555555555555".into(),
            name: "溯洄的 MacBook".into(),
            endpoints: vec!["https://192.168.1.5:18742".into()],
            certificate_sha256: "ab".repeat(32),
            pairing_id: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into(),
            secret: random_token(),
            expires_at: 1_700_000_000,
        }
    }

    #[test]
    fn offer_round_trips_through_the_qr_uri() {
        let original = offer();
        original.validate().unwrap();
        let uri = original.to_uri();
        assert!(uri.starts_with("cyime://pair?v=2&data="));

        // 按手机端 `offer()` 的做法解回来。
        let encoded = uri.strip_prefix("cyime://pair?v=2&data=").unwrap();
        let bytes = URL_SAFE_NO_PAD.decode(encoded).unwrap();
        assert!(bytes.len() <= MAX_OFFER_BYTES);
        let value: Value = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(value["v"], 2);
        assert_eq!(value["server_id"], original.server_id);
        assert_eq!(value["name"], original.name);
        assert_eq!(value["certificate_sha256"], original.certificate_sha256);
        assert_eq!(value["pairing_id"], original.pairing_id);
        assert_eq!(value["secret"], original.secret);
        assert_eq!(value["expires_at"], original.expires_at);
        assert_eq!(value["endpoints"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn token_shape_matches_the_android_expectation() {
        for _ in 0..64 {
            let token = random_token();
            assert!(is_valid_token(&token), "{token}");
            assert_eq!(token.len(), TOKEN_LEN);
        }
    }

    #[test]
    fn fingerprint_and_uuid_validation() {
        assert!(is_valid_fingerprint(&"0123456789abcdef".repeat(4)));
        assert!(!is_valid_fingerprint(&"0123456789ABCDEF".repeat(4)), "必须小写");
        assert!(!is_valid_fingerprint(&"ab".repeat(31)));

        assert!(is_valid_uuid("11111111-2222-3333-4444-555555555555"));
        assert!(!is_valid_uuid("111111112222-3333-4444-555555555555"));
        assert!(!is_valid_uuid("11111111-2222-3333-4444-55555555555"));
        assert!(!is_valid_uuid("gggggggg-2222-3333-4444-555555555555"));
    }

    #[test]
    fn local_origins_accepted() {
        for value in [
            "https://192.168.1.5:18742",
            "https://10.0.0.2:1",
            "https://172.16.0.9:65535",
            "https://127.0.0.1:18742",
            "https://169.254.1.1:18742",
            "https://[::1]:18742",
            "https://[fd00::1]:18742",
        ] {
            assert!(is_local_origin(value), "{value} 应被接受");
        }
    }

    #[test]
    fn non_local_origins_rejected() {
        for value in [
            "http://192.168.1.5:18742",     // 必须 https
            "https://example.com:18742",     // 不收 DNS 名
            "https://192.168.1.5",           // 缺端口
            "https://192.168.1.5:0",         // 端口 0
            "https://192.168.1.5:70000",     // 端口越界
            "https://user@192.168.1.5:18742",// 不收 userinfo
            "https://192.168.1.5:18742/x",   // 不收路径
            "https://192.168.1.5:18742?q=1", // 不收查询
            "https://8.8.8.8:18742",         // 公网地址
        ] {
            assert!(!is_local_origin(value), "{value} 应被拒绝");
        }
    }

    #[test]
    fn offer_validation_rejects_bad_endpoints() {
        let mut bad = offer();
        bad.endpoints = vec!["https://example.com:18742".into()];
        assert!(bad.validate().is_err());

        let mut empty = offer();
        empty.endpoints.clear();
        assert!(empty.validate().is_err());

        let mut too_many = offer();
        too_many.endpoints = vec!["https://192.168.1.5:18742".into(); MAX_ENDPOINTS + 1];
        assert!(too_many.validate().is_err());
    }

    #[test]
    fn pair_request_parsing() {
        let secret = random_token();
        let body = json!({
            "v": 2,
            "pairing_id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "secret": secret,
            "client_id": "99999999-8888-7777-6666-555555555555",
            "client_name": "Pixel 8",
            "client_kind": "android",
        });
        let parsed = PairRequest::parse(&body).unwrap();
        assert_eq!(parsed.client_id, "99999999-8888-7777-6666-555555555555");
        assert_eq!(parsed.client_name, "Pixel 8");
    }

    #[test]
    fn pair_request_rejects_wrong_version_and_shapes() {
        let secret = random_token();
        let base = json!({
            "v": 2,
            "pairing_id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "secret": secret,
            "client_id": "99999999-8888-7777-6666-555555555555",
        });

        let mut wrong_version = base.clone();
        wrong_version["v"] = json!(1);
        assert!(PairRequest::parse(&wrong_version).is_err());

        let mut bad_secret = base.clone();
        bad_secret["secret"] = json!("too-short");
        assert!(PairRequest::parse(&bad_secret).is_err());

        let mut bad_id = base.clone();
        bad_id["client_id"] = json!("not-a-uuid");
        assert!(PairRequest::parse(&bad_id).is_err());

        let mut missing = base.clone();
        missing.as_object_mut().unwrap().remove("pairing_id");
        assert!(PairRequest::parse(&missing).is_err());
    }

    #[test]
    fn client_name_is_sanitized() {
        let secret = random_token();
        let long = "设".repeat(200);
        let body = json!({
            "v": 2,
            "pairing_id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "secret": secret,
            "client_id": "99999999-8888-7777-6666-555555555555",
            "client_name": format!("{long}\u{0007}"),
        });
        let parsed = PairRequest::parse(&body).unwrap();
        assert_eq!(parsed.client_name.chars().count(), 64, "截到 64 字符");
        assert!(!parsed.client_name.contains('\u{0007}'), "控制字符要剔掉");
    }

    #[test]
    fn empty_client_name_falls_back() {
        let secret = random_token();
        let body = json!({
            "v": 2,
            "pairing_id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "secret": secret,
            "client_id": "99999999-8888-7777-6666-555555555555",
            "client_name": "   ",
        });
        assert_eq!(PairRequest::parse(&body).unwrap().client_name, "CyIME 设备");
    }

    #[test]
    fn pair_response_carries_the_expected_fields() {
        let token = random_token();
        let response = pair_response(
            "11111111-2222-3333-4444-555555555555",
            "溯洄的 MacBook",
            "77777777-6666-5555-4444-333333333333",
            &token,
        );
        assert_eq!(response["v"], 2);
        assert_eq!(response["server_id"], "11111111-2222-3333-4444-555555555555");
        assert_eq!(response["device_id"], "77777777-6666-5555-4444-333333333333");
        assert!(is_valid_token(response["access_token"].as_str().unwrap()));
    }

    #[test]
    fn constant_time_compare() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }
}
