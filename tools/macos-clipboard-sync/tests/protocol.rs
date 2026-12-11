//! 用真实 HTTP 请求打真实服务端，覆盖手机端插件（安卓 `plugins/cyime-windows-sync/main.lua`）
//! 的实际调用序列：`testConnection` / `pull` / `push`，以及各错误码。
//!
//! 剪贴板用内存实现，不碰系统剪贴板，所以这套测试在任何平台上都能跑。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use base64::Engine as _;
use cyime_clipboard_sync::config::{Config, SharedConfig};
use cyime_clipboard_sync::profile::sha256_hex;
use cyime_clipboard_sync::server::{self, ClipboardPort, RunningServer, Shared, WriteOutcome};

const CODE: &str = "0123456789ABCDEF";

/// 内存剪贴板。把“系统里的真实状态”和“本端缓存认知”分成两套：
///
/// - `text` / `system`：剪贴板上此刻到底是什么，别的应用改了就会变；
/// - `cache_text` / `cached`：本端缓存视图，只有成功读/写之后才跟上。
///
/// 这样才能测出“服务端拿缓存当基线”或“失败写入把别人的内容删掉”这类缺陷。
struct MemoryClipboard {
    text: Option<String>,
    /// 系统层面的序号：别的应用一改剪贴板，它就变。
    system: u64,
    cache_text: Option<String>,
    /// 本端缓存认知的序号。
    cached: u64,
    writes: usize,
    /// 下次 `read()` 时发生的外部复制：系统变了，本次快照作废。
    external_on_read: Option<String>,
    /// 下次提交写入时发生的外部复制。
    external_on_write: Option<String>,
    /// 写入一律失败，模拟剪贴板正被占用。
    fail_writes: bool,
}

impl MemoryClipboard {
    fn new(text: Option<&str>) -> Self {
        Self {
            text: text.map(str::to_string),
            system: 1,
            cache_text: text.map(str::to_string),
            cached: 1,
            writes: 0,
            external_on_read: None,
            external_on_write: None,
            fail_writes: false,
        }
    }

    /// 别处复制了新内容：系统状态变了，缓存还不知道。
    fn external_copy(&mut self, text: &str) {
        self.text = Some(text.to_string());
        self.system += 1;
    }
}

impl ClipboardPort for MemoryClipboard {
    fn read(&mut self) -> Option<String> {
        if let Some(copied) = self.external_on_read.take() {
            // 读的过程中换了内容：这次快照不可信。
            // 与真实实现一致——缓存内容清空、缓存版本不前进，让后续写入检查因版本不符而冲突。
            self.external_copy(&copied);
            self.cache_text = None;
            return None;
        }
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
        if let Some(copied) = self.external_on_write.take() {
            self.external_copy(&copied);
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
        if self.fail_writes {
            return WriteOutcome::Failed;
        }
        self.text = Some(text.to_string());
        self.system += 1;
        self.cached = self.system;
        self.cache_text = self.text.clone();
        self.writes += 1;
        WriteOutcome::Written
    }
}

/// 能让测试从外面检查/干预同一块剪贴板。
#[derive(Clone)]
struct SharedMemory(Arc<std::sync::Mutex<MemoryClipboard>>);

impl SharedMemory {
    fn new(clipboard: MemoryClipboard) -> Self {
        Self(Arc::new(std::sync::Mutex::new(clipboard)))
    }

    fn writes(&self) -> usize {
        self.0.lock().unwrap().writes
    }

    /// 模拟电脑上复制了新内容（即时生效）。
    fn set_text(&self, text: &str) {
        self.0.lock().unwrap().external_copy(text);
    }

    /// 下一次 `read()` 期间别人复制了新内容。
    fn copy_during_read(&self, text: &str) {
        self.0.lock().unwrap().external_on_read = Some(text.to_string());
    }

    /// 下一次提交写入时别人复制了新内容。
    fn copy_before_write(&self, text: &str) {
        self.0.lock().unwrap().external_on_write = Some(text.to_string());
    }

    /// 剪贴板上实际是什么（以系统为准），用来断言“没被覆盖”。
    fn actual_text(&self) -> Option<String> {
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

struct Fixture {
    port: u16,
    clipboard: SharedMemory,
    server: Option<RunningServer>,
}

impl Fixture {
    fn with(clipboard: MemoryClipboard) -> Self {
        Self::with_config(clipboard, Config {
            port: 0,
            pairing_code: CODE.to_string(),
            send_enabled: true,
            ..Config::default()
        })
    }

    fn with_config(clipboard: MemoryClipboard, config: Config) -> Self {
        let clipboard = SharedMemory::new(clipboard);
        let shared = Arc::new(Shared::new(
            SharedConfig::new(config),
            Box::new(clipboard.clone()),
        ));
        let server = server::start(0, shared).expect("服务应能监听随机端口");
        let port = server.port();
        assert_ne!(port, 0, "应拿到系统分配的端口");
        Self {
            port,
            clipboard,
            server: Some(server),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            server.stop();
        }
    }
}

/// 一次裸 HTTP 往返：请求手写、响应手工解析，不引入额外依赖。
fn request(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("连接本机端口");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();

    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");

    stream.write_all(head.as_bytes()).unwrap();
    if let Some(body) = body {
        stream.write_all(body).unwrap();
    }
    stream.flush().unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();

    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("响应要有头体分隔");
    let head_text = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = head_text.split("\r\n");
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("状态行要有状态码")
        .parse()
        .expect("状态码是数字");

    let headers: Vec<(String, String)> = lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
        })
        .collect();

    let mut body = raw[split + 4..].to_vec();
    // chunked 响应的可能：解码成裸字节。
    if headers
        .iter()
        .any(|(name, value)| name == "transfer-encoding" && value.eq_ignore_ascii_case("chunked"))
    {
        body = decode_chunked(&body);
    }
    (status, headers, body)
}

fn decode_chunked(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(end) = raw.windows(2).position(|window| window == b"\r\n") else {
            return out;
        };
        let size_text = String::from_utf8_lossy(&raw[..end]);
        let size = usize::from_str_radix(size_text.trim(), 16).unwrap_or(0);
        if size == 0 {
            return out;
        }
        let start = end + 2;
        if raw.len() < start + size {
            return out;
        }
        out.extend_from_slice(&raw[start..start + size]);
        raw = &raw[start + size..];
        if raw.starts_with(b"\r\n") {
            raw = &raw[2..];
        }
    }
}

fn basic(code: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("cyime:{code}"))
    )
}

fn auth() -> String {
    basic(CODE)
}

fn profile_json(text: &str) -> Vec<u8> {
    serde_json::json!({
        "type": "text",
        "hash": sha256_hex(text.as_bytes()),
        "text": text,
        "has_data": false,
        "data_name": null,
        "size": text.len() as u64,
        "source": "CyIME-Android",
    })
    .to_string()
    .into_bytes()
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn json(body: &[u8]) -> serde_json::Value {
    serde_json::from_slice(body).expect("响应体应是 JSON")
}

// ── 手机端 testConnection：GET 拿到 200 或 204 即视为连通 ──────────────────

#[test]
fn test_connection_succeeds_on_both_200_and_204() {
    let empty = Fixture::with(MemoryClipboard::new(None));
    let (status, _, _) = request(
        empty.port,
        "GET",
        "/api/clipboard",
        &[("Authorization", &auth())],
        None,
    );
    assert_eq!(status, 204, "空剪贴板应回 204");

    let filled = Fixture::with(MemoryClipboard::new(Some("电脑初始文本")));
    let (status, headers, body) = request(
        filled.port,
        "GET",
        "/api/clipboard",
        &[("Authorization", &auth())],
        None,
    );
    assert_eq!(status, 200);
    let value = json(&body);
    assert_eq!(value["text"], "电脑初始文本");
    assert_eq!(value["type"], "text");
    assert_eq!(value["has_data"], false);
    assert!(value["data_name"].is_null());
    assert_eq!(value["source"], "CyIME-macOS");
    assert_eq!(value["hash"], sha256_hex("电脑初始文本".as_bytes()));
    assert_eq!(header(&headers, "etag"), Some(format!("\"{}\"", value["hash"].as_str().unwrap()).as_str()));
}

// ── 手机端 pull：带 If-None-Match，未变更回 304 ─────────────────────────────

#[test]
fn pull_uses_etag_and_returns_304_when_unchanged() {
    let fixture = Fixture::with(MemoryClipboard::new(Some("中文\n换行 😀")));
    let (status, headers, body) = request(
        fixture.port,
        "GET",
        "/api/clipboard",
        &[("Authorization", &auth())],
        None,
    );
    assert_eq!(status, 200);
    let etag = header(&headers, "etag").expect("200 要带 ETag").to_string();
    let first = json(&body);
    assert_eq!(first["text"], "中文\n换行 😀");
    assert_eq!(first["size"], "中文\n换行 😀".len() as u64);

    let (status, headers, body) = request(
        fixture.port,
        "GET",
        "/api/clipboard",
        &[("Authorization", &auth()), ("If-None-Match", &etag)],
        None,
    );
    assert_eq!(status, 304, "同一内容应回 304");
    assert!(body.is_empty());
    assert_eq!(header(&headers, "etag"), Some(etag.as_str()));
}

#[test]
fn pull_returns_200_again_after_computer_copies_something_else() {
    let fixture = Fixture::with(MemoryClipboard::new(Some("第一条")));
    let (_, headers, _) = request(
        fixture.port,
        "GET",
        "/api/clipboard",
        &[("Authorization", &auth())],
        None,
    );
    let etag = header(&headers, "etag").unwrap().to_string();

    // 模拟电脑上换了内容。
    fixture.clipboard.set_text("第二条");
    let (status, headers, body) = request(
        fixture.port,
        "GET",
        "/api/clipboard",
        &[("Authorization", &auth()), ("If-None-Match", &etag)],
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(json(&body)["text"], "第二条");
    assert_ne!(header(&headers, "etag").unwrap(), etag);
}

// ── 手机端 push：PUT 写入，返回同一份 profile 让手机核对 hash ───────────────

#[test]
fn push_writes_clipboard_and_echoes_matching_hash() {
    let fixture = Fixture::with(MemoryClipboard::new(None));
    let text = "手机：中文\n换行 😀\r\n第二行";
    let (status, headers, body) = request(
        fixture.port,
        "PUT",
        "/api/clipboard",
        &[("Authorization", &auth()), ("Content-Type", "application/json")],
        Some(&profile_json(text)),
    );
    assert_eq!(status, 200);
    let echoed = json(&body);
    assert_eq!(echoed["text"], text);
    assert_eq!(echoed["hash"], sha256_hex(text.as_bytes()));
    assert!(header(&headers, "etag").is_some());

    // 手机下一次 GET 应该拿到这条。
    let (status, _, body) = request(
        fixture.port,
        "GET",
        "/api/clipboard",
        &[("Authorization", &auth())],
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(json(&body)["text"], text);
}

#[test]
fn push_same_text_twice_does_not_rewrite() {
    let fixture = Fixture::with(MemoryClipboard::new(None));
    for _ in 0..2 {
        let (status, _, _) = request(
            fixture.port,
            "PUT",
            "/api/clipboard",
            &[("Authorization", &auth())],
            Some(&profile_json("同一条")),
        );
        assert_eq!(status, 200);
    }
    assert_eq!(fixture.clipboard.writes(), 1);
}

// ── 错误路径 ───────────────────────────────────────────────────────────────

#[test]
fn wrong_pairing_code_gets_401() {
    let fixture = Fixture::with(MemoryClipboard::new(Some("内容")));
    let (status, _, _) = request(
        fixture.port,
        "GET",
        "/api/clipboard",
        &[("Authorization", &basic("FFFFFFFFFFFFFFFF"))],
        None,
    );
    assert_eq!(status, 401);

    let (status, _, _) = request(fixture.port, "GET", "/api/clipboard", &[], None);
    assert_eq!(status, 401, "没有 Authorization 也是 401");
}

/// 关掉「电脑 → 手机」时必须回 204 而不是 403。
///
/// 403 会让 main.lua 的连接测试（固定走 GET）报失败，也会让每 2 秒的轮询进入
/// 共享退避，连带拖住仍启用的「手机 → 电脑」。204 在客户端就是“没有可同步内容”。
#[test]
fn disabled_phone_read_returns_204_not_403() {
    let fixture = Fixture::with_config(
        MemoryClipboard::new(Some("电脑上的内容")),
        Config {
            port: 0,
            pairing_code: CODE.to_string(),
            send_enabled: false,
            ..Config::default()
        },
    );

    let (status, _, body) = request(
        fixture.port,
        "GET",
        "/api/clipboard",
        &[("Authorization", &auth())],
        None,
    );
    assert_eq!(status, 204, "关闭读取后应当作没有可同步内容");
    assert!(body.is_empty(), "204 不带内容");

    // 同一时刻手机 → 电脑仍然可用：不能被 403 拖进退避。
    let (status, _, _) = request(
        fixture.port,
        "PUT",
        "/api/clipboard",
        &[("Authorization", &auth())],
        Some(&profile_json("手机上复制的")),
    );
    assert_eq!(status, 200, "关闭电脑→手机后，手机→电脑仍应正常");
}

#[test]
fn oversized_text_gets_413() {
    let fixture = Fixture::with(MemoryClipboard::new(None));
    let big = "x".repeat(65_537);
    let (status, _, _) = request(
        fixture.port,
        "PUT",
        "/api/clipboard",
        &[("Authorization", &auth())],
        Some(&profile_json(&big)),
    );
    assert_eq!(status, 413);
    assert_eq!(fixture.clipboard.writes(), 0);
}

#[test]
fn bad_body_gets_400_and_writes_nothing() {
    let fixture = Fixture::with(MemoryClipboard::new(None));
    for body in [
        b"not json".to_vec(),
        b"{}".to_vec(),
        serde_json::json!({"type":"text","hash":"deadbeef","text":"hi","size":2}).to_string().into_bytes(),
        serde_json::json!({"type":"text","hash":sha256_hex(b"hi"),"text":"hi","size":99}).to_string().into_bytes(),
        profile_json("   "),
    ] {
        let (status, _, _) = request(
            fixture.port,
            "PUT",
            "/api/clipboard",
            &[("Authorization", &auth())],
            Some(&body),
        );
        assert_eq!(status, 400, "坏请求体应回 400：{:?}", String::from_utf8_lossy(&body));
    }
    assert_eq!(fixture.clipboard.writes(), 0);
}

#[test]
fn sensitive_or_file_clipboard_returns_204() {
    // 内存剪贴板返回 None 就是“不可同步”，对应图片/文件/敏感标记。
    let fixture = Fixture::with(MemoryClipboard::new(None));
    let (status, _, body) = request(
        fixture.port,
        "GET",
        "/api/clipboard",
        &[("Authorization", &auth())],
        None,
    );
    assert_eq!(status, 204);
    assert!(body.is_empty());
}

#[test]
fn clipboard_changed_before_commit_gets_409() {
    let fixture = Fixture::with(MemoryClipboard::new(Some("旧内容")));
    // 读请求体期间别人复制了新内容。
    fixture.clipboard.copy_before_write("别人刚复制的");

    let (status, _, _) = request(
        fixture.port,
        "PUT",
        "/api/clipboard",
        &[("Authorization", &auth())],
        Some(&profile_json("新内容")),
    );
    assert_eq!(status, 409, "处理期间剪贴板被改过应回 409");
    assert_eq!(fixture.clipboard.writes(), 0, "409 不能写入");
    assert_eq!(
        fixture.clipboard.actual_text().as_deref(),
        Some("别人刚复制的"),
        "不能把别人刚复制的内容覆盖掉"
    );
}

/// 服务端取初始快照时正好赶上外部复制：这次快照不可信，
/// 绝对不能把它变化后的版本号当成自己的写入基线，否则接下来就会覆盖那条新内容。
#[test]
fn conflict_seen_while_taking_initial_snapshot_is_not_swallowed() {
    let fixture = Fixture::with(MemoryClipboard::new(Some("电脑的旧内容")));
    fixture.clipboard.copy_during_read("别人刚复制的");

    let (status, _, _) = request(
        fixture.port,
        "PUT",
        "/api/clipboard",
        &[("Authorization", &auth())],
        Some(&profile_json("手机的")),
    );
    assert_eq!(status, 409, "取快照时已观测到的冲突不能被当成新基线");
    assert_eq!(fixture.clipboard.writes(), 0);
    assert_eq!(
        fixture.clipboard.actual_text().as_deref(),
        Some("别人刚复制的"),
        "不能把别人刚复制的内容覆盖掉"
    );
}

/// 只比缓存里的序号是不够的：别的应用复制了新内容时，缓存根本不知道，
/// 服务端必须主动向系统查一次。这里让推送文本恰好等于缓存里的旧文本，
/// 如果只比缓存就会走到“已经一样、跳过写入”并回 200，实际剪贴板却是另一条。
#[test]
fn put_equal_to_stale_cache_still_reports_conflict() {
    let fixture = Fixture::with(MemoryClipboard::new(Some("同一条")));
    fixture.clipboard.copy_before_write("另一条");

    let (status, _, _) = request(
        fixture.port,
        "PUT",
        "/api/clipboard",
        &[("Authorization", &auth())],
        Some(&profile_json("同一条")),
    );
    assert_eq!(status, 409, "外部已变动时不能回 200 骗客户端");
    assert_eq!(fixture.clipboard.writes(), 0);
    assert_eq!(
        fixture.clipboard.actual_text().as_deref(),
        Some("另一条"),
        "409 时不能把别人刚复制的内容覆盖掉"
    );
}

/// 请求体体积上限（安卓端 `MAX_BODY` 256 KiB）要真卡住，而不只是靠文本上限 incidentally 拦住。
/// 恰好 256 KiB 能进到 JSON 解析（所以是 400），超一字节则在读体阶段直接 413。
#[test]
fn request_body_size_limit_is_enforced_before_parsing() {
    const MAX_BODY: usize = 262_144;

    let fixture = Fixture::with(MemoryClipboard::new(None));
    let at_limit = vec![b'x'; MAX_BODY];
    let (status, _, _) = request(
        fixture.port,
        "PUT",
        "/api/clipboard",
        &[("Authorization", &auth())],
        Some(&at_limit),
    );
    assert_eq!(status, 400, "恰好 256 KiB 应进到解析阶段（内容不合法）而非被体积拦下");

    let fixture = Fixture::with(MemoryClipboard::new(None));
    let over = vec![b'x'; MAX_BODY + 1];
    let (status, _, _) = request(
        fixture.port,
        "PUT",
        "/api/clipboard",
        &[("Authorization", &auth())],
        Some(&over),
    );
    assert_eq!(status, 413, "超 256 KiB 应在读体阶段就拒");
    assert_eq!(fixture.clipboard.writes(), 0);
}

#[test]
fn clipboard_write_failure_gets_503() {
    let mut clipboard = MemoryClipboard::new(None);
    clipboard.fail_writes = true;
    let fixture = Fixture::with(clipboard);
    let (status, _, _) = request(
        fixture.port,
        "PUT",
        "/api/clipboard",
        &[("Authorization", &auth())],
        Some(&profile_json("写入会失败")),
    );
    assert_eq!(status, 503);
}

#[test]
fn unknown_path_and_method_are_rejected() {
    let fixture = Fixture::with(MemoryClipboard::new(Some("内容")));
    let (status, _, _) = request(
        fixture.port,
        "GET",
        "/api/status",
        &[("Authorization", &auth())],
        None,
    );
    assert_eq!(status, 404);

    let (status, _, _) = request(
        fixture.port,
        "DELETE",
        "/api/clipboard",
        &[("Authorization", &auth())],
        None,
    );
    assert_eq!(status, 405);
}

#[test]
fn root_serves_plain_health_text() {
    let fixture = Fixture::with(MemoryClipboard::new(None));
    let (status, headers, body) = request(fixture.port, "GET", "/", &[], None);
    assert_eq!(status, 200);
    assert!(header(&headers, "content-type").unwrap().starts_with("text/plain"));
    assert!(String::from_utf8_lossy(&body).contains("CyIME"));
}

#[test]
fn listener_can_restart_on_the_same_port_after_serving_http() {
    let shared = Arc::new(Shared::new(
        SharedConfig::new(Config::default()),
        Box::new(MemoryClipboard::new(None)),
    ));
    let mut listener = server::start(0, Arc::clone(&shared)).unwrap();
    let port = listener.port();

    for _ in 0..10 {
        assert_eq!(request(port, "GET", "/", &[], None).0, 200);
        listener.stop();
        listener = server::start(port, Arc::clone(&shared)).expect("应能立即重绑同一端口");
    }

    assert_eq!(request(port, "GET", "/", &[], None).0, 200);
    listener.stop();
}

// ── 模拟手机端完整一轮：拉 → 推 → 再拉 ─────────────────────────────────────

/// 手机端 push 成功后会把 PUT 响应的 ETag 当即当作已同步版本（main.lua 的
/// `appliedEtag = etag(resp)`）。所以紧接着的 GET 带这个 ETag 必须是 304，
/// 否则手机每轮都要重写一次自己剪贴板。
#[test]
fn pull_after_push_uses_put_etag_and_gets_304() {
    let fixture = Fixture::with(MemoryClipboard::new(Some("电脑的")));
    let text = "手机刚复制的";

    let (status, headers, body) = request(
        fixture.port,
        "PUT",
        "/api/clipboard",
        &[("Authorization", &auth())],
        Some(&profile_json(text)),
    );
    assert_eq!(status, 200);
    assert_eq!(json(&body)["text"], text);
    let put_etag = header(&headers, "etag")
        .expect("PUT 响应要带 ETag，客户端靠它当作已同步版本")
        .to_string();

    let (status, _, body) = request(
        fixture.port,
        "GET",
        "/api/clipboard",
        &[("Authorization", &auth()), ("If-None-Match", &put_etag)],
        None,
    );
    assert_eq!(status, 304, "PUT 的 ETag 应与随后 GET 的一致");
    assert!(body.is_empty());
}

/// 请求体按原始字节算的上限：恰好 64 KiB 收，超一字节拒。
#[test]
fn body_size_boundary_is_exact() {
    const MAX: usize = 65_536;

    let fixture = Fixture::with(MemoryClipboard::new(None));
    let exact = "x".repeat(MAX);
    let (status, _, _) = request(
        fixture.port,
        "PUT",
        "/api/clipboard",
        &[("Authorization", &auth())],
        Some(&profile_json(&exact)),
    );
    assert_eq!(status, 200, "恰好 64 KiB 应接受");

    let fixture = Fixture::with(MemoryClipboard::new(None));
    let over = "x".repeat(MAX + 1);
    let (status, _, _) = request(
        fixture.port,
        "PUT",
        "/api/clipboard",
        &[("Authorization", &auth())],
        Some(&profile_json(&over)),
    );
    assert_eq!(status, 413, "超一字节应拒绝");
    assert_eq!(fixture.clipboard.writes(), 0);
}

/// 安卓端的 OkHttp 对较大的 PUT 可能不发 Content-Length 而用 chunked，
/// 那条路径也要能正确读到请求体。
#[test]
fn chunked_request_body_without_content_length() {
    let fixture = Fixture::with(MemoryClipboard::new(None));
    let text = "分块传过来的中文 😀";
    let body = profile_json(text);

    let mut stream = TcpStream::connect(("127.0.0.1", fixture.port)).expect("连接");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();

    let head = format!(
        "PUT /api/clipboard HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
         Authorization: {}\r\nTransfer-Encoding: chunked\r\n\r\n",
        auth()
    );
    stream.write_all(head.as_bytes()).unwrap();
    // 切成两片，每片前带十六进制长度。
    let split = body.len() / 2;
    for piece in [&body[..split], &body[split..]] {
        stream
            .write_all(format!("{:x}\r\n", piece.len()).as_bytes())
            .unwrap();
        stream.write_all(piece).unwrap();
        stream.write_all(b"\r\n").unwrap();
    }
    stream.write_all(b"0\r\n\r\n").unwrap();
    stream.flush().unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("响应要有头体分隔");
    let status: u16 = String::from_utf8_lossy(&raw[..head_end])
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(status, 200, "chunked 请求体应能正常处理");
    assert_eq!(fixture.clipboard.writes(), 1);
}

/// 在同一条 TCP 连接上发两次请求，确认服务端支持 keep-alive。
/// 手机端的 OkHttp 会复用连接，这是每 2 秒轮询的实际形态。
#[test]
fn connection_reuse_works_like_the_phone_http_client() {
    let fixture = Fixture::with(MemoryClipboard::new(Some("第一条")));
    let mut stream = TcpStream::connect(("127.0.0.1", fixture.port)).expect("连接");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();

    for expected in ["第一条", "第二条"] {
        let request = format!(
            "GET /api/clipboard HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {}\r\n\r\n",
            auth()
        );
        stream.write_all(request.as_bytes()).unwrap();
        stream.flush().unwrap();

        let (status, headers, body) = read_one_response(&mut stream);
        assert_eq!(status, 200, "第 {expected} 次请求");
        assert_eq!(json(&body)["text"], expected);
        let _ = headers;

        fixture.clipboard.set_text("第二条");
    }
}

/// 从流里读一个完整的 HTTP 响应，按 Content-Length 截断，不读到 EOF。
fn read_one_response(stream: &mut TcpStream) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];

    // 先读到头部结束。
    let head_end = loop {
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let read = stream.read(&mut chunk).expect("读响应头");
        assert_ne!(read, 0, "连接被提前关闭");
        buffer.extend_from_slice(&chunk[..read]);
    };

    let head_text = String::from_utf8_lossy(&buffer[..head_end]).to_string();
    let mut lines = head_text.split("\r\n");
    let status: u16 = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
        })
        .collect();

    let length: usize = header(&headers, "content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);

    let body_start = head_end + 4;
    let mut body = buffer[body_start..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut chunk).expect("读响应体");
        assert_ne!(read, 0, "连接被提前关闭");
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(length);
    (status, headers, body)
}

#[test]
fn full_round_trip_matches_android_plugin_sequence() {
    let fixture = Fixture::with(MemoryClipboard::new(Some("电脑上复制的")));

    // 1. 手机打开键盘，pull 一次。
    let (status, headers, body) = request(
        fixture.port,
        "GET",
        "/api/clipboard",
        &[("Authorization", &auth()), ("Accept", "application/json")],
        None,
    );
    assert_eq!(status, 200);
    let etag = header(&headers, "etag").unwrap().to_string();
    assert_eq!(json(&body)["text"], "电脑上复制的");

    // 2. 手机复制了别的内容，push 过来。
    let phone_text = "手机上复制的 🧪";
    let (status, _, _) = request(
        fixture.port,
        "PUT",
        "/api/clipboard",
        &[("Authorization", &auth()), ("Content-Type", "application/json")],
        Some(&profile_json(phone_text)),
    );
    assert_eq!(status, 200);

    // 3. 手机再 pull：内容变了，不能再给 304。
    let (status, _, body) = request(
        fixture.port,
        "GET",
        "/api/clipboard",
        &[("Authorization", &auth()), ("If-None-Match", &etag)],
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(json(&body)["text"], phone_text);

    // 4. 手机确认收到后再 pull：现在应该 304。
    let (_, headers, _) = request(
        fixture.port,
        "GET",
        "/api/clipboard",
        &[("Authorization", &auth())],
        None,
    );
    let fresh_etag = header(&headers, "etag").unwrap().to_string();
    let (status, _, _) = request(
        fixture.port,
        "GET",
        "/api/clipboard",
        &[("Authorization", &auth()), ("If-None-Match", &fresh_etag)],
        None,
    );
    assert_eq!(status, 304);
}
