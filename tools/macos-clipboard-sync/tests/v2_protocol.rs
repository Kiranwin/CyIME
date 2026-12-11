#![allow(unused_variables)]

//! v2 端到端：真实 TLS + 真实 HTTP，按安卓客户端的顺序走一遍。
//!
//! 手机端的行为逐条照 `WindowsSecureTransport.kt` / `WindowsPairingProtocol.kt` 来：
//! 只认叶证书指纹、Bearer 用 `[A-Za-z0-9_-]{43}`、`If-None-Match` 带引号、
//! 403+`sync_paused` 表示方向暂停。

use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use cyime_clipboard_sync::server::{ClipboardPort, WriteOutcome};
use cyime_clipboard_sync::v2::listener::{self, DirectionFlags, V2Server};
use cyime_clipboard_sync::v2::{self, http, tls, State};

const TOKEN_RE: &str = "[A-Za-z0-9_-]{43}";

// ── 内存剪贴板 ────────────────────────────────────────────────────────────

struct MemoryClipboard {
    text: Option<String>,
    system: u64,
    cache_text: Option<String>,
    cached: u64,
    writes: usize,
    fail_next_write: bool,
}

impl MemoryClipboard {
    fn new(text: Option<&str>) -> Self {
        Self {
            text: text.map(str::to_string),
            system: 1,
            cache_text: text.map(str::to_string),
            cached: 1,
            writes: 0,
            fail_next_write: false,
        }
    }
}

impl ClipboardPort for MemoryClipboard {
    fn read(&mut self) -> Option<String> {
        self.cached = self.system;
        self.cache_text = self.text.clone();
        self.cache_text.clone()
    }

    fn current(&self) -> Option<String> {
        self.cache_text.clone()
    }

    fn generation(&self) -> u64 {
        self.cached
    }

    fn write_if_unchanged(&mut self, expected: u64, text: &str) -> WriteOutcome {
        if std::mem::take(&mut self.fail_next_write) {
            return WriteOutcome::Failed;
        }
        if self.system != expected {
            self.cached = self.system;
            self.cache_text = None;
            return WriteOutcome::Conflict;
        }
        if self.text.as_deref() == Some(text) {
            self.cached = self.system;
            self.cache_text = self.text.clone();
            return WriteOutcome::AlreadySame;
        }
        self.text = Some(text.to_string());
        self.system += 1;
        self.cached = self.system;
        self.cache_text = self.text.clone();
        self.writes += 1;
        WriteOutcome::Written
    }
}

/// 让测试能从外面看/改同一块剪贴板。
#[derive(Clone)]
struct SharedMemory(Arc<Mutex<MemoryClipboard>>);

impl SharedMemory {
    fn new(text: Option<&str>) -> Self {
        Self(Arc::new(Mutex::new(MemoryClipboard::new(text))))
    }
    fn writes(&self) -> usize {
        self.0.lock().unwrap().writes
    }
    fn text(&self) -> Option<String> {
        self.0.lock().unwrap().text.clone()
    }
}

impl ClipboardPort for SharedMemory {
    fn read(&mut self) -> Option<String> {
        self.0.lock().unwrap().read()
    }
    fn current(&self) -> Option<String> {
        self.0.lock().unwrap().current()
    }
    fn generation(&self) -> u64 {
        self.0.lock().unwrap().generation()
    }
    fn write_if_unchanged(&mut self, expected: u64, text: &str) -> WriteOutcome {
        self.0.lock().unwrap().write_if_unchanged(expected, text)
    }
}

// ── 起一个 v2 服务 ────────────────────────────────────────────────────────

struct Fixture {
    port: u16,
    fingerprint: String,
    state: Arc<State>,
    clipboard: SharedMemory,
    directions: Arc<DirectionFlags>,
    server: Option<V2Server>,
    dir: std::path::PathBuf,
}

impl Fixture {
    fn new(initial: Option<&str>) -> Self {
        let (cert, key, fingerprint) = tls::generate_identity();
        let config = tls::server_config(cert, key).unwrap();
        let clipboard = SharedMemory::new(initial);
        let state = Arc::new(State::new(
            v2::uuid_v4(),
            "测试用的 Mac".into(),
            fingerprint.clone(),
            Box::new(clipboard.clone()),
        ));
        let directions = Arc::new(DirectionFlags::new(true, true));
        let server = listener::start(0, Arc::clone(&state), config, Arc::clone(&directions)).unwrap();
        let port = server.port;

        // 一个独立的临时目录，用来放"手机"的证书。
        let dir = std::env::temp_dir().join(format!("cyime-v2-test-{}", v2::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        Self {
            port,
            fingerprint,
            state,
            clipboard,
            directions,
            server: Some(server),
            dir,
        }
    }

    fn endpoint(&self) -> String {
        format!("https://127.0.0.1:{}", self.port)
    }

    /// 开一个配对窗口，返回二维码文本。
    fn open_offer(&self) -> String {
        let mut now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // 每次开窗口把时间往前挪一点，避免同一秒内多次开窗口。
        now += 1;
        self.state
            .open_offer(vec![self.endpoint()], 120, now)
            .expect("二维码应能生成")
    }

    /// 完整配对一次，返回 (token, 我们分配的 device_id)。
    fn pair(&self, client_id: &str) -> (String, String) {
        let uri = self.open_offer();
        let offer = parse_offer(&uri);
        let body = serde_json::json!({
            "v": 2,
            "pairing_id": offer["pairing_id"],
            "secret": offer["secret"],
            "client_id": client_id,
            "client_name": "测试手机",
            "client_kind": "android",
        });
        let (status, _, response) = self.https("POST", "/api/pair", None, Some(&body.to_string()));
        assert_eq!(
            status,
            201,
            "配对应当成功：{}",
            String::from_utf8_lossy(&response)
        );
        let value: serde_json::Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(value["v"], 2);
        assert_eq!(value["server_id"], offer["server_id"]);
        let token = value["access_token"].as_str().unwrap().to_string();
        assert!(
            regex_like(&token, TOKEN_RE),
            "access_token 必须是 43 字符 base64url：{token}"
        );
        (token, value["device_id"].as_str().unwrap().to_string())
    }

    fn https(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> (u16, Vec<(String, String)>, Vec<u8>) {
        https_pinned(self.port, &self.fingerprint, method, path, token, body, None)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
        if let Some(server) = self.server.take() {
            server.stop();
        }
    }
}

/// 只认 `pin` 那张证书的 HTTPS 请求。`etag` 给 `If-None-Match`。
#[allow(clippy::too_many_arguments)]
fn https_pinned(
    port: u16,
    pin: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
    etag: Option<&str>,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let config = tls::client_config(pin);
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
    let mut connection = rustls::ClientConnection::new(config, name).unwrap();
    let mut socket = TcpStream::connect(("127.0.0.1", port)).expect("连接服务端");
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    connection.complete_io(&mut socket).expect("TLS 握手");

    let payload = body.unwrap_or("").as_bytes();
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: application/json\r\nConnection: close\r\n");
    if let Some(token) = token {
        head.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(etag) = etag {
        head.push_str(&format!("If-None-Match: \"{etag}\"\r\n"));
    }
    if body.is_some() {
        head.push_str(&format!(
            "Content-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    head.push_str("\r\n");

    let mut stream = rustls::Stream::new(&mut connection, &mut socket);
    stream.write_all(head.as_bytes()).unwrap();
    if body.is_some() {
        stream.write_all(payload).unwrap();
    }
    stream.flush().unwrap();

    let mut reader = BufReader::new(&mut stream);
    let response = http::read_response(&mut reader).expect("读取响应");
    (response.status, response.headers, response.body)
}

/// 极端简化版正则：`[A-Za-z0-9_-]{43}`。
fn regex_like(value: &str, pattern: &str) -> bool {
    if pattern == TOKEN_RE {
        return value.len() == 43
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    }
    false
}

/// 按手机端 `WindowsPairingProtocol.offer()` 的做法解二维码。
fn parse_offer(uri: &str) -> serde_json::Value {
    let encoded = uri
        .strip_prefix("cyime://pair?v=2&data=")
        .expect("二维码前缀不对");
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .expect("二维码不是合法 base64url");
    assert!(bytes.len() <= 4096, "二维码内容过长");
    let value: serde_json::Value = serde_json::from_slice(&bytes).expect("二维码不是合法 JSON");
    assert_eq!(value["v"], 2);
    assert!(cyime_clipboard_sync::v2::pairing::is_valid_uuid(
        value["server_id"].as_str().unwrap()
    ));
    assert!(cyime_clipboard_sync::v2::pairing::is_valid_uuid(
        value["pairing_id"].as_str().unwrap()
    ));
    assert!(cyime_clipboard_sync::v2::pairing::is_valid_fingerprint(
        value["certificate_sha256"].as_str().unwrap()
    ));
    assert!(cyime_clipboard_sync::v2::pairing::is_valid_token(
        value["secret"].as_str().unwrap()
    ));
    let endpoints = value["endpoints"].as_array().unwrap();
    assert!(!endpoints.is_empty() && endpoints.len() <= 8);
    for endpoint in endpoints {
        assert!(cyime_clipboard_sync::v2::pairing::is_local_origin(
            endpoint.as_str().unwrap()
        ));
    }
    value
}

fn json(body: &[u8]) -> serde_json::Value {
    serde_json::from_slice(body).expect("响应体应是 JSON")
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

// ── 用例 ──────────────────────────────────────────────────────────────────

#[test]
fn qr_pairing_issues_a_usable_token() {
    let fixture = Fixture::new(Some("电脑上的内容"));
    let (token, device_id) = fixture.pair("11111111-2222-3333-4444-555555555555");

    let (status, headers, body) = fixture.https("GET", "/api/status", Some(&token), None);
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let status_json = json(&body);
    assert_eq!(status_json["v"], 2);
    assert_eq!(status_json["connected"], true);
    assert_eq!(status_json["device_id"], device_id);
    assert_eq!(status_json["send_enabled"], true);
    assert_eq!(status_json["receive_enabled"], true);
    assert_eq!(status_json["push"], false, "还没登记推送目标");
}

#[test]
fn pairing_requires_the_current_window() {
    let fixture = Fixture::new(None);
    // 没开窗口：合法格式的请求也应得到 410。
    let body = serde_json::json!({
        "v": 2,
        "pairing_id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        "secret": cyime_clipboard_sync::v2::pairing::random_token(),
        "client_id": "11111111-2222-3333-4444-555555555555",
    });
    let (status, headers, body) = fixture.https("POST", "/api/pair", None, Some(&body.to_string()));
    assert_eq!(status, 410, "没开窗口时应回 410");

    // 格式不对的请求先被格式校验挡住。
    let malformed = serde_json::json!({
        "v": 2,
        "pairing_id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        "secret": "too-short",
        "client_id": "11111111-2222-3333-4444-555555555555",
    });
    let (status, headers, body) = fixture.https("POST", "/api/pair", None, Some(&malformed.to_string()));
    assert_eq!(status, 400, "secret 长度不对应回 400");

    // 窗口开着但密钥不对。
    let uri = fixture.open_offer();
    let offer = parse_offer(&uri);
    let wrong_secret = serde_json::json!({
        "v": 2,
        "pairing_id": offer["pairing_id"],
        "secret": cyime_clipboard_sync::v2::pairing::random_token(),
        "client_id": "11111111-2222-3333-4444-555555555555",
    });
    let (status, headers, body) = fixture.https("POST", "/api/pair", None, Some(&wrong_secret.to_string()));
    assert_eq!(status, 401, "密钥不对应回 401");

    // 配对成功后窗口立即作废。
    fixture.pair("22222222-3333-4444-5555-666666666666");
    let (status, headers, body) = fixture.https("POST", "/api/pair", None, Some(&wrong_secret.to_string()));
    assert_eq!(status, 410, "窗口已作废");
}

#[test]
fn unknown_token_gets_401() {
    let fixture = Fixture::new(Some("内容"));
    let (status, headers, body) = fixture.https("GET", "/api/status", Some(&"a".repeat(43)), None);
    assert_eq!(status, 401);

    let (status, headers, body) = fixture.https("GET", "/api/status", None, None);
    assert_eq!(status, 401, "没带令牌也是 401");
}

#[test]
fn pull_returns_profile_with_stamp_and_supports_etag() {
    let fixture = Fixture::new(Some("电脑上复制的"));
    let (token, _) = fixture.pair("11111111-2222-3333-4444-555555555555");

    let (status, headers, body) = fixture.https("GET", "/api/clipboard", Some(&token), None);
    assert_eq!(status, 200);
    let profile = json(&body);
    assert_eq!(profile["type"], "text");
    assert_eq!(profile["text"], "电脑上复制的");
    assert_eq!(profile["has_data"], false);
    assert!(profile["data_name"].is_null());
    assert!(profile["stamp"].as_u64().unwrap() > 0, "v2 必须带序号");
    let hash = profile["hash"].as_str().unwrap();
    assert_eq!(hash, cyime_clipboard_sync::profile::sha256_hex("电脑上复制的".as_bytes()));

    let etag = header(&headers, "etag").expect("200 要带 ETag").to_string();
    assert_eq!(etag, format!("\"{hash}\""));

    // 手机端拉过一次就会把 ETag 带着再来。
    let (status, _, body) = https_pinned(
        fixture.port,
        &fixture.fingerprint,
        "GET",
        "/api/clipboard",
        Some(&token),
        None,
        Some(hash),
    );
    assert_eq!(status, 304, "同一内容应回 304");
    assert!(body.is_empty());
}

#[test]
fn empty_clipboard_returns_204() {
    let fixture = Fixture::new(None);
    let (token, _) = fixture.pair("11111111-2222-3333-4444-555555555555");
    let (status, headers, body) = fixture.https("GET", "/api/clipboard", Some(&token), None);
    assert_eq!(status, 204, "客户端据此不清空自己的剪贴板");
    assert!(body.is_empty());
}

#[test]
fn push_writes_clipboard_and_echoes_the_hash() {
    let fixture = Fixture::new(None);
    let (token, _) = fixture.pair("11111111-2222-3333-4444-555555555555");

    let text = "手机：中文\n换行 😀";
    let expected_hash = cyime_clipboard_sync::profile::sha256_hex(text.as_bytes());
    let request = serde_json::json!({
        "type": "text",
        "hash": expected_hash,
        "text": text,
        "has_data": false,
        "data_name": null,
        "size": text.len(),
        "source": "CyIME-Android",
        "stamp": 1_700_000_000_000u64,
    });
    let (status, headers, response) = fixture.https(
        "PUT",
        "/api/clipboard",
        Some(&token),
        Some(&request.to_string()),
    );
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&response));
    let echoed = json(&response);
    assert_eq!(echoed["text"], text);
    assert_eq!(echoed["hash"], expected_hash.as_str());
    assert_eq!(echoed["stamp"], 1_700_000_000_000u64, "序号沿用手机给的");
    assert_eq!(fixture.clipboard.text().as_deref(), Some(text));
    assert_eq!(fixture.clipboard.writes(), 1);

    // 再推一次同一条：不重复写，但仍回 200（否则客户端会一直重试）。
    let (status, headers, response) = fixture.https(
        "PUT",
        "/api/clipboard",
        Some(&token),
        Some(&request.to_string()),
    );
    assert_eq!(status, 200);
    assert_eq!(fixture.clipboard.writes(), 1, "同一条不该重复写入");
}

#[test]
fn older_remote_item_is_accepted_without_writing() {
    let fixture = Fixture::new(Some("更新的本地内容"));
    let (token, _) = fixture.pair("11111111-2222-3333-4444-555555555555");

    // 先让电脑侧的那条有个较新的序号。
    let (status, headers, body) = fixture.https("GET", "/api/clipboard", Some(&token), None);
    assert_eq!(status, 200);
    let local_stamp = json(&body)["stamp"].as_u64().unwrap();

    let text = "手机上的旧内容";
    let request = serde_json::json!({
        "type": "text",
        "hash": cyime_clipboard_sync::profile::sha256_hex(text.as_bytes()),
        "text": text,
        "has_data": false,
        "size": text.len(),
        "stamp": local_stamp.saturating_sub(1_000),
    });
    let (status, headers, body) = fixture.https(
        "PUT",
        "/api/clipboard",
        Some(&token),
        Some(&request.to_string()),
    );
    // 比手头这条旧：回 200 让客户端别再重试，但不覆盖。
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        fixture.clipboard.text().as_deref(),
        Some("更新的本地内容"),
        "旧内容不应覆盖"
    );
}

#[test]
fn failed_write_does_not_consume_remote_stamp() {
    let fixture = Fixture::new(None);
    let (token, _) = fixture.pair("11111111-2222-3333-4444-555555555555");
    fixture.clipboard.0.lock().unwrap().fail_next_write = true;
    let profile = v2::build_profile("手机重试的文字", v2::clock::now_ms()).to_string();
    let put = || fixture.https("PUT", "/api/clipboard", Some(&token), Some(&profile)).0;

    assert_eq!(put(), 503);
    assert_eq!(fixture.clipboard.writes(), 0);
    assert_eq!(put(), 200);
    assert_eq!(fixture.clipboard.text().as_deref(), Some("手机重试的文字"));
    assert!(fixture.state.poll_local_copy().1.is_none(), "远端条目不能触发回推");
}

#[test]
fn saved_pairing_survives_restart_and_revocation_survives_reload() {
    use cyime_clipboard_sync::v2::storage::Identity;

    let mut fixture = Fixture::new(None);
    fixture.server.take().unwrap().stop();
    let dir = fixture.dir.join("state");
    let devices = dir.join("v2-devices.json");
    let identity = Identity::load_or_create(&dir).unwrap();
    let make_state = || {
        let identity = Identity::load_or_create(&dir).unwrap();
        Arc::new(State::persistent(
            identity.id,
            "测试 Mac".into(),
            identity.fingerprint,
            Arc::new(Mutex::new(Box::new(fixture.clipboard.clone()))),
            devices.clone(),
        ).unwrap())
    };
    let client = "11111111-2222-3333-4444-555555555555";
    fixture.state = make_state();
    fixture.fingerprint = identity.fingerprint.clone();
    assert_eq!(fixture.state.server_id, identity.id);
    fixture.server = Some(listener::start(fixture.port, Arc::clone(&fixture.state), Arc::clone(&identity.tls), Arc::clone(&fixture.directions)).unwrap());
    let (token, _) = fixture.pair(client);
    fixture.server.take().unwrap().stop();

    let identity = Identity::load_or_create(&dir).unwrap();
    assert_eq!(identity.fingerprint, fixture.fingerprint);
    fixture.state = make_state();
    fixture.server = Some(listener::start(fixture.port, Arc::clone(&fixture.state), identity.tls, Arc::clone(&fixture.directions)).unwrap());
    let status = || fixture.https("GET", "/api/status", Some(&token), None).0;
    assert_eq!(status(), 200);
    fixture.state.forget_device(client).unwrap();
    assert_eq!(status(), 401);
    assert!(make_state().paired_devices().is_empty());
    assert!(!std::fs::read_to_string(&devices).unwrap().contains(&token));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [&devices, &dir.join("v2-identity.json")] {
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}

#[test]
fn peer_registration_enables_push_and_reports_it() {
    let fixture = Fixture::new(Some("内容"));
    let (token, _) = fixture.pair("11111111-2222-3333-4444-555555555555");

    let phone_fingerprint = "cd".repeat(32);
    let phone_token = cyime_clipboard_sync::v2::pairing::random_token();
    let body = serde_json::json!({
        "v": 2,
        "id": "99999999-8888-7777-6666-555555555555",
        "client_id": "11111111-2222-3333-4444-555555555555",
        "name": "测试手机",
        "port": 18741,
        "fingerprint": phone_fingerprint,
        "token": phone_token,
    });
    let (status, headers, body) = fixture.https(
        "POST",
        "/api/peer",
        Some(&token),
        Some(&body.to_string()),
    );
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));

    let (_, _, status_body) = fixture.https("GET", "/api/status", Some(&token), None);
    let status_json = json(&status_body);
    assert_eq!(status_json["push"], true);
    assert_eq!(status_json["push_pin"], phone_fingerprint);
    assert_eq!(status_json["push_port"], 18741);

    // 登记的推送目标应该能取出来。
    let targets = v2::push_targets(&fixture.state);
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].1.origin, "https://127.0.0.1:18741");
}

#[test]
fn paused_direction_reports_sync_paused() {
    let fixture = Fixture::new(Some("电脑上的内容"));
    let (token, _) = fixture.pair("11111111-2222-3333-4444-555555555555");

    // 关掉「电脑 → 手机」。
    fixture.directions.send.store(false, Ordering::SeqCst);
    let (status, headers, body) = fixture.https("GET", "/api/clipboard", Some(&token), None);
    assert_eq!(status, 403, "暂停时回 403");
    let value = json(&body);
    assert_eq!(value["sync_paused"], true, "客户端靠这个字段判断是暂停而不是出错");
    assert_eq!(value["send_enabled"], false);

    // 另一个方向仍然可用。
    let text = "手机仍能推过来";
    let payload = serde_json::json!({
        "type": "text",
        "hash": cyime_clipboard_sync::profile::sha256_hex(text.as_bytes()),
        "text": text,
        "has_data": false,
        "size": text.len(),
        "stamp": 1_800_000_000_000u64,
    });
    let (status, headers, body) = fixture.https(
        "PUT",
        "/api/clipboard",
        Some(&token),
        Some(&payload.to_string()),
    );
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(fixture.clipboard.text().as_deref(), Some(text));
}

#[test]
fn re_pairing_keeps_the_device_id_and_rotates_the_token() {
    let fixture = Fixture::new(None);
    let client_id = "11111111-2222-3333-4444-555555555555";
    let (first_token, first_device) = fixture.pair(client_id);
    let (second_token, second_device) = fixture.pair(client_id);

    assert_ne!(first_token, second_token, "重新配对要换令牌");
    assert_eq!(first_device, second_device, "device_id 保持稳定");

    let (status, headers, body) = fixture.https("GET", "/api/status", Some(&first_token), None);
    assert_eq!(status, 401, "旧令牌应失效");
    let (status, headers, body) = fixture.https("GET", "/api/status", Some(&second_token), None);
    assert_eq!(status, 200);
}

#[test]
fn wrong_certificate_fingerprint_fails_the_handshake() {
    let fixture = Fixture::new(Some("内容"));
    // 用另一张证书的指纹去连：应当握手失败。
    let (_, _, other) = tls::generate_identity();
    let config = tls::client_config(&other);
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
    let mut connection = rustls::ClientConnection::new(config, name).unwrap();
    let mut socket = TcpStream::connect(("127.0.0.1", fixture.port)).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    assert!(connection.complete_io(&mut socket).is_err(), "指纹不符必须握手失败");
}

#[test]
fn keep_alive_allows_several_requests_on_one_connection() {
    let fixture = Fixture::new(Some("第一条"));
    let (token, _) = fixture.pair("11111111-2222-3333-4444-555555555555");

    let config = tls::client_config(&fixture.fingerprint);
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
    let mut connection = rustls::ClientConnection::new(config, name).unwrap();
    let mut socket = TcpStream::connect(("127.0.0.1", fixture.port)).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    connection.complete_io(&mut socket).unwrap();

    let mut stream = rustls::Stream::new(&mut connection, &mut socket);
    for _ in 0..3 {
        let head = format!(
            "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut reader = BufReader::new(&mut stream);
        let response = http::read_response(&mut reader).expect("同一条连接上的响应");
        assert_eq!(response.status, 200);
    }
}

/// 电脑复制了新内容 → 推给登记过的手机（用一个假手机服务端接）。
#[test]
fn pushes_to_the_phone_when_the_computer_copies() {
    let fixture = Fixture::new(Some("电脑的"));
    let (token, _) = fixture.pair("11111111-2222-3333-4444-555555555555");

    // 假手机：自己的证书 + 自己的监听，记下收到的请求。
    let (phone_cert, phone_key, phone_fingerprint) = tls::generate_identity();
    let phone_tls = tls::server_config(phone_cert, phone_key).unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let phone_port = listener.local_addr().unwrap().port();
    let received: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&received);

    std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let mut connection = rustls::ServerConnection::new(phone_tls).unwrap();
            let mut stream = stream;
            if connection.complete_io(&mut stream).is_err() {
                return;
            }
            let mut io = PhoneIo {
                connection,
                socket: stream,
            };
            let mut reader = BufReader::new(&mut io);
            if let Ok(Some(request)) = http::read_request(&mut reader) {
                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&request.body) {
                    sink.lock().unwrap().push(value);
                }
                let response = http::Response::json(200, &serde_json::json!({"ok": true}));
                let _ = http::write_response(reader.get_mut(), &response, false);
            }
        }
    });

    // 手机把自己登记为推送目标。
    let phone_grant = cyime_clipboard_sync::v2::pairing::random_token();
    let body = serde_json::json!({
        "v": 2,
        "id": "99999999-8888-7777-6666-555555555555",
        "client_id": "11111111-2222-3333-4444-555555555555",
        "port": phone_port,
        "fingerprint": phone_fingerprint,
        "token": phone_grant,
    });
    let (status, headers, body) = fixture.https(
        "POST",
        "/api/peer",
        Some(&token),
        Some(&body.to_string()),
    );
    assert_eq!(status, 200);

    let targets = v2::push_targets(&fixture.state);
    assert_eq!(targets.len(), 1);

    let text = "电脑刚复制的 🍎";
    let profile = v2::build_profile(text, 1_900_000_000_000);
    let status = v2::push::push_profile(&targets[0].1, &profile).expect("推送应当成功");
    assert_eq!(status, 200);

    // 等假手机把请求收完。
    for _ in 0..50 {
        if !received.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let got = received.lock().unwrap();
    assert_eq!(got.len(), 1, "假手机应当收到一次推送");
    assert_eq!(got[0]["text"], text);
    assert_eq!(got[0]["stamp"], 1_900_000_000_000u64);
}

/// 假手机侧的读写适配（与 listener 里同一个思路）。
struct PhoneIo {
    connection: rustls::ServerConnection,
    socket: TcpStream,
}

impl Read for PhoneIo {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        rustls::Stream::new(&mut self.connection, &mut self.socket).read(buf)
    }
}

impl Write for PhoneIo {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        rustls::Stream::new(&mut self.connection, &mut self.socket).write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        rustls::Stream::new(&mut self.connection, &mut self.socket).flush()
    }
}

/// 同一个端点连续开停：端口能立刻重绑。
#[test]
fn server_can_restart_on_the_same_port() {
    let (cert, key, fingerprint) = tls::generate_identity();
    let config = tls::server_config(cert, key).unwrap();
    let state = Arc::new(State::new(
        v2::uuid_v4(),
        "测试".into(),
        fingerprint.clone(),
        Box::new(SharedMemory::new(None)),
    ));
    let directions = Arc::new(DirectionFlags::new(true, true));
    let bogus_token = "a".repeat(43);

    let mut server = listener::start(0, Arc::clone(&state), Arc::clone(&config), Arc::clone(&directions))
        .unwrap();
    let port = server.port;

    for round in 0..5 {
        let (status, _, _) = https_pinned(
            port,
            &fingerprint,
            "GET",
            "/api/status",
            Some(&bogus_token),
            None,
            None,
        );
        assert_eq!(status, 401, "第 {round} 轮：端口应当是通的");

        server.stop();
        server = listener::start(port, Arc::clone(&state), Arc::clone(&config), Arc::clone(&directions))
            .unwrap_or_else(|error| panic!("第 {round} 轮重绑失败：{error}"));
        assert_eq!(server.port, port);
    }
    server.stop();
}
