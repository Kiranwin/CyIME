//! v1 HTTP 服务端：手机（安卓内置 Windows 同步插件）作为客户端来拉和推。
//!
//! 只认 `GET` / `PUT` `/api/clipboard`，Basic 认证用户名固定 `cyime`、密码是配对码。
//! 状态码与安卓 `main.lua` 的 `responseError` / `pull` 一一对应：
//! 401 配对码错、409 剪贴板刚被改、413 文本过大、503 写入失败、204 没有可同步内容。
//! 注意：不用 403。客户端把 403 当“方向被禁”报错并进入共享退避，会拖住另一方向。

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use socket2::{Domain, Protocol, Socket, Type};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::config::SharedConfig;
use crate::profile::{
    body_fits, build_profile, etag_for, etag_matches, is_syncable_text, validate_incoming,
    IncomingError, MAX_BODY_BYTES,
};

const PATH: &str = "/api/clipboard";
const USER: &str = "cyime";
const JSON: &str = "application/json; charset=utf-8";

/// 写入结果。`Written` 与 `AlreadySame` 都可以回 200，其余分别对应 409 / 503。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WriteOutcome {
    /// 确实写进去了，而且回读确认就是这条。
    Written,
    /// 剪贴板已经是这条，没重复写。
    AlreadySame,
    /// 期间被别的应用改过，没写。
    Conflict,
    /// 写了但无法确认结果（或被标记为不可同步）。
    Failed,
}

/// 剪贴板后端。平台相关实现（NSPasteboard）在 bin 里提供；测试用内存实现。
pub trait ClipboardPort: Send {
    /// 当前剪贴板文本；不可同步（图片、文件、敏感标记）时 None。
    fn read(&mut self) -> Option<String>;
    /// 上次 read / write 时看到的内容，不应重新访问系统剪贴板。
    fn current(&self) -> Option<String>;
    /// 上次 read / write 时的变更序号。
    fn generation(&self) -> u64;
    /// 系统当前变更序号，不读取剪贴板内容。
    fn poll_generation(&self) -> u64 {
        self.generation()
    }
    /// 只在系统变更序号仍为 `expected` 时写入。
    ///
    /// 检查与写入必须在同一把锁内完成，中间不能插任何可能改变认知的读：
    /// 否则“已观测到别人复制了新内容”之后仍会覆盖它。
    fn write_if_unchanged(&mut self, expected: u64, text: &str) -> WriteOutcome;
    /// 写入并打上敏感标记（菜单里复制配对码用）；不产生一次待同步的复制。
    fn write_secret(&mut self, text: &str) -> bool {
        matches!(
            self.write_if_unchanged(self.generation(), text),
            WriteOutcome::Written | WriteOutcome::AlreadySame
        )
    }
}

pub type SharedClipboard = Arc<Mutex<Box<dyn ClipboardPort>>>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Direction {
    /// 手机 → 电脑（PUT）。
    ToComputer,
    /// 电脑 → 手机（GET）。
    ToPhone,
}

impl Direction {
    pub fn label(self) -> &'static str {
        match self {
            Direction::ToComputer => "手机 → 电脑",
            Direction::ToPhone => "电脑 → 手机",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SyncEvent {
    pub at: SystemTime,
    pub direction: Direction,
    pub bytes: usize,
}

/// 服务端与菜单共享的状态。
pub struct Shared {
    pub config: SharedConfig,
    clipboard: SharedClipboard,
    last_event: Mutex<Option<SyncEvent>>,
    /// 监听意外停止的原因（非用户主动停）。菜单用它把“看着开着其实不通”暴露出来。
    listener_down: Mutex<Option<String>>,
}

impl Shared {
    pub fn new(config: SharedConfig, clipboard: Box<dyn ClipboardPort>) -> Self {
        Self {
            config,
            clipboard: Arc::new(Mutex::new(clipboard)),
            last_event: Mutex::new(None),
            listener_down: Mutex::new(None),
        }
    }

    pub fn clipboard(&self) -> SharedClipboard {
        Arc::clone(&self.clipboard)
    }

    pub fn last_event(&self) -> Option<SyncEvent> {
        self.last_event
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 监听意外停止时记下原因；重新启动时由菜单清掉。
    pub fn listener_down(&self) -> Option<String> {
        self.listener_down
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set_listener_down(&self, reason: Option<String>) {
        *self
            .listener_down
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = reason;
    }

    fn note(&self, direction: Direction, bytes: usize) {
        let mut guard = self
            .last_event
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(SyncEvent {
            at: SystemTime::now(),
            direction,
            bytes,
        });
    }

    fn lock_clipboard(&self) -> std::sync::MutexGuard<'_, Box<dyn ClipboardPort>> {
        self.clipboard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 菜单里「复制地址/配对码」用：写入并打上敏感标记，不产生一次待同步的复制。
    pub fn write_secret(&self, text: &str) -> bool {
        self.lock_clipboard().write_secret(text)
    }
}

/// 正在运行的监听。`stop` 等待请求线程退出，并让 tiny_http 释放监听。
pub struct RunningServer {
    server: Arc<Server>,
    stopping: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl RunningServer {
    /// 实际监听端口。传 0 时系统分配，测试靠它拿到真实端口。
    pub fn port(&self) -> u16 {
        self.server
            .server_addr()
            .to_ip()
            .map(|addr| addr.port())
            .unwrap_or(0)
    }

    /// 主动停：先置标志再唤醒，让循环区分“用户要停”和“自己出错”。
    pub fn stop(mut self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.server.unblock();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn bind_listener(port: u16) -> io::Result<TcpListener> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    // 请求结束后，已关闭的连接还可能处于 TIME_WAIT。
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    let addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into();
    let deadline = Instant::now() + Duration::from_millis(250);
    loop {
        match socket.bind(&addr) {
            Ok(()) => break,
            // tiny_http 在独立的 accept 线程里关闭旧监听，可能稍晚于 stop 返回。
            Err(error)
                if port != 0
                    && error.kind() == io::ErrorKind::AddrInUse
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
    socket.listen(128)?;
    Ok(socket.into())
}

/// 在 `0.0.0.0:port` 上监听。端口被占用等错误原样返回，交给界面提示。
pub fn start(port: u16, shared: Arc<Shared>) -> Result<RunningServer, String> {
    let listener = bind_listener(port).map_err(|error| format!("无法监听端口 {port}：{error}"))?;
    let server = Server::from_listener(listener, None)
        .map_err(|error| format!("无法启动端口 {port} 的 HTTP 服务：{error}"))?;
    let server = Arc::new(server);
    shared.set_listener_down(None);

    let handle = Arc::clone(&server);
    let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = Arc::clone(&stopping);
    let shared_for_thread = Arc::clone(&shared);

    let thread = std::thread::Builder::new()
        .name("cyime-clipboard-http".into())
        .spawn(move || {
            // 用 recv_timeout 而不是 `for request in incoming_requests()`：
            // 后者的 next() 是 `recv().ok()`，任何一次内部错误都会静默结束迭代，
            // 线程退出、端口不再响应，而菜单仍显示“已开启”。这里把错误记下来。
            loop {
                match handle.recv_timeout(std::time::Duration::from_millis(500)) {
                    Ok(Some(request)) => serve(request, &shared_for_thread),
                    Ok(None) => {
                        if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                            break;
                        }
                    }
                    Err(error) => {
                        if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                            break;
                        }
                        shared_for_thread
                            .set_listener_down(Some(format!("监听意外停止：{error}")));
                        break;
                    }
                }
            }
        })
        .map_err(|error| format!("无法启动服务线程：{error}"))?;

    Ok(RunningServer {
        server,
        stopping,
        thread: Some(thread),
    })
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("静态头名称合法")
}

struct Reply {
    status: u16,
    body: Vec<u8>,
    etag: Option<String>,
}

impl Reply {
    fn json(status: u16, value: &serde_json::Value, etag: Option<String>) -> Self {
        Self {
            status,
            body: value.to_string().into_bytes(),
            etag,
        }
    }

    fn error(status: u16, message: &str) -> Self {
        Self::json(status, &serde_json::json!({ "error": message }), None)
    }

    fn empty(status: u16) -> Self {
        Self {
            status,
            body: Vec::new(),
            etag: None,
        }
    }

    fn text(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.as_bytes().to_vec(),
            etag: None,
        }
    }

    fn send(self, request: Request, content_type: &str) {
        let mut response = Response::from_data(self.body).with_status_code(self.status);
        response.add_header(header("Content-Type", content_type));
        response.add_header(header("Cache-Control", "no-store"));
        if let Some(etag) = self.etag {
            response.add_header(header("ETag", &etag));
        }
        let _ = request.respond(response);
    }
}

fn serve(mut request: Request, shared: &Shared) {
    let url = request.url().to_string();
    let path = url.split('?').next().unwrap_or("");
    let method = request.method().clone();

    if path != PATH {
        if method == Method::Get && path == "/" {
            Reply::text(200, "CyIME clipboard sync\n").send(request, "text/plain; charset=utf-8");
        } else {
            Reply::error(404, "没有这个地址").send(request, JSON);
        }
        return;
    }

    if !authorized(request.headers(), &shared.config.get().pairing_code) {
        Reply::error(401, "配对码不正确").send(request, JSON);
        return;
    }

    let reply = match method {
        Method::Get => handle_get(&request, shared),
        Method::Put => handle_put(&mut request, shared),
        _ => Reply::error(405, "只支持 GET 和 PUT"),
    };
    reply.send(request, JSON);
}

/// Basic 认证，用户名固定 `cyime`。按字节定长比较，不因前缀相同提前返回。
fn authorized(headers: &[Header], code: &str) -> bool {
    let Some(value) = header_value(headers, "Authorization") else {
        return false;
    };
    let encoded = value
        .strip_prefix("Basic ")
        .or_else(|| value.strip_prefix("basic "));
    let Some(encoded) = encoded else {
        return false;
    };
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(encoded.trim()) else {
        return false;
    };
    let Ok(decoded) = String::from_utf8(decoded) else {
        return false;
    };
    let expected = format!("{USER}:{code}");
    constant_time_eq(decoded.as_bytes(), expected.as_bytes())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

fn header_value<'a>(headers: &'a [Header], name: &'static str) -> Option<&'a str> {
    headers
        .iter()
        .find(|header| header.field.equiv(name))
        .map(|header| header.value.as_str())
}

fn handle_get(request: &Request, shared: &Shared) -> Reply {
    if !shared.config.get().send_enabled {
        // 关掉「电脑 → 手机」时回 204，而不是 403。
        // 403 会让 main.lua 的连接测试（固定走 GET）报失败，也会让每 2 秒的轮询
        // 进入共享退避，连带拖住仍启用的「手机 → 电脑」。204 在客户端就是
        // “没有可同步内容”，不影响另一方向。
        return Reply::empty(204);
    }

    let text = shared.lock_clipboard().read();
    let Some(text) = text.filter(|text| is_syncable_text(text)) else {
        // 没有可同步的文本（空剪贴板、图片、文件、密码管理器写入的敏感内容）。
        // 204 让手机保留自己的剪贴板，不要清空。
        return Reply::empty(204);
    };

    let profile = build_profile(&text);
    // 原文在 64 KiB 内，但 JSON 转义后可能超出安卓响应体上限；这种当真同步不了。
    if !body_fits(&profile) {
        return Reply::empty(204);
    }
    let hash = profile["hash"].as_str().unwrap_or_default().to_string();
    let etag = etag_for(&hash);

    if let Some(if_none_match) = header_value(request.headers(), "If-None-Match") {
        if etag_matches(if_none_match, &hash) {
            return Reply {
                status: 304,
                body: Vec::new(),
                etag: Some(etag),
            };
        }
    }

    shared.note(Direction::ToPhone, text.len());
    Reply::json(200, &profile, Some(etag))
}

fn handle_put(request: &mut Request, shared: &Shared) -> Reply {
    // 记下开始时的系统变更序号：读请求体期间若被别的应用改过，提交前会发现。
    let start_count = {
        let mut clipboard = shared.lock_clipboard();
        let _ = clipboard.read();
        clipboard.generation()
    };

    let body = match read_limited(request, MAX_BODY_BYTES) {
        Ok(body) => body,
        Err(TooLarge::Yes) => return Reply::error(413, "请求体过大"),
        Err(TooLarge::ReadFailed) => return Reply::error(400, "无法读取请求体"),
    };

    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return Reply::error(400, "请求体不是合法 JSON");
    };

    let text = match validate_incoming(&value) {
        Ok(text) => text,
        Err(IncomingError::TooLarge) => return Reply::error(413, "文本超过 64 KiB"),
        Err(IncomingError::Malformed(message)) => return Reply::error(400, message),
    };

    let profile = build_profile(&text);
    if !body_fits(&profile) {
        // 能收下却回不出可校验的回显，手机那边会判“未确认收到”，不如直接拒。
        return Reply::error(413, "文本转义后超过请求大小限制");
    }
    let hash = profile["hash"].as_str().unwrap_or_default().to_string();
    let etag = etag_for(&hash);

    let mut clipboard = shared.lock_clipboard();
    // 检查与写入放在同一次调用里完成：中间不插任何读，
    // 否则“已经看见别人复制了新内容”之后仍会把那条覆盖掉。
    match clipboard.write_if_unchanged(start_count, &text) {
        WriteOutcome::Written | WriteOutcome::AlreadySame => {}
        WriteOutcome::Conflict => return Reply::error(409, "电脑剪贴板刚发生变化"),
        WriteOutcome::Failed => return Reply::error(503, "电脑剪贴板正在使用中"),
    }
    drop(clipboard);

    shared.note(Direction::ToComputer, text.len());
    Reply::json(200, &profile, Some(etag))
}

enum TooLarge {
    Yes,
    ReadFailed,
}

/// 读请求体，最多 `limit` 字节。
fn read_limited(request: &mut Request, limit: usize) -> Result<Vec<u8>, TooLarge> {
    use std::io::Read;

    if let Some(length) = request.body_length() {
        if length > limit {
            return Err(TooLarge::Yes);
        }
    }
    let mut buffer = Vec::new();
    let mut reader = request.as_reader().take(limit as u64 + 1);
    if reader.read_to_end(&mut buffer).is_err() {
        return Err(TooLarge::ReadFailed);
    }
    if buffer.len() > limit {
        return Err(TooLarge::Yes);
    }
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(user: &str, password: &str) -> String {
        use base64::engine::general_purpose::STANDARD;
        format!("Basic {}", STANDARD.encode(format!("{user}:{password}")))
    }

    fn headers(value: &str) -> Vec<Header> {
        vec![header("Authorization", value)]
    }

    #[test]
    fn accepts_correct_pairing_code() {
        assert!(authorized(&headers(&auth("cyime", "0123456789ABCDEF")), "0123456789ABCDEF"));
    }

    #[test]
    fn rejects_wrong_user_or_code() {
        assert!(!authorized(&headers(&auth("admin", "0123456789ABCDEF")), "0123456789ABCDEF"));
        assert!(!authorized(&headers(&auth("cyime", "wrong")), "0123456789ABCDEF"));
        assert!(!authorized(&headers(&auth("cyime", "0123456789ABCDEFx")), "0123456789ABCDEF"));
        assert!(!authorized(&[], "0123456789ABCDEF"));
    }

    #[test]
    fn rejects_malformed_authorization_header() {
        assert!(!authorized(&headers("Bearer abc"), "0123456789ABCDEF"));
        assert!(!authorized(&headers("Basic !!!"), "0123456789ABCDEF"));
        let mut raw = Vec::new();
        raw.extend_from_slice(b"Basic ");
        raw.extend_from_slice(b"////");
        // 非法 UTF-8 的 base64 也算失败。
        assert!(!authorized(&[header("Authorization", &String::from_utf8_lossy(&raw))], "0123456789ABCDEF"));
    }

    #[test]
    fn basic_prefix_is_case_insensitive() {
        let value = auth("cyime", "0123456789ABCDEF");
        let lower = value.replacen("Basic", "basic", 1);
        assert!(authorized(&headers(&lower), "0123456789ABCDEF"));
    }

    #[test]
    fn constant_time_eq_is_length_sensitive() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }
}
