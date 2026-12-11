//! v2：加密扫码配对协议。手机端走内置的「电脑互联」通道，不需要改手机。
//!
//! 与 v1 的关键差别：
//! - TLS + 固定服务端证书指纹（不是明文 HTTP + Basic）
//! - Bearer 令牌（43 字符 base64url），配对时一次性发放
//! - 每条剪贴板带 `stamp` 序号，用于多设备排序
//! - **403 + `sync_paused` 是正常的“这个方向被暂停”信号**，客户端会照此暂停而不是报错重试
//!   （v1 里 403 只能当错误用，所以 v1 干脆不做方向开关）
//! - 支持反向推送：手机通过 `POST /api/peer` 把自己的监听地址交给我们
//!
//! 契约来源（安卓端）：
//! - `WindowsSecureTransport.kt` 客户端如何发请求、如何校验响应
//! - `WindowsPairingProtocol.kt` 二维码解析、profile 与 registration 校验
//! - `DeviceHost.kt` 手机当服务端时的同一套端点（路由、status、peer 的字段照它）

pub mod clock;
pub mod http;
pub mod listener;
pub mod pairing;
pub mod push;
pub mod storage;
pub mod tls;

use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::profile::{body_fits, etag_for, etag_matches, is_syncable_text, sha256_hex};
use crate::server::{ClipboardPort, SharedClipboard, WriteOutcome};
use clock::Clock;
use pairing::{is_valid_token, random_token};

const MAX_NAME: usize = 64;
/// 单台电脑最多配对几台设备（与手机端 `DeviceHost.MAX_DEVICES` 一致）。
pub const MAX_DEVICES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushTarget {
    /// 手机自己的设备 id（`POST /api/peer` 里的 `id`）。
    pub device_id: String,
    /// `https://<ip>:<port>`：地址取自那次请求的远端 IP，端口取自请求体。
    pub origin: String,
    /// 手机监听用的证书指纹。
    pub fingerprint: String,
    /// 我们推给手机时用的 Bearer。
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Device {
    /// 手机在配对请求里给的 `client_id`。
    pub client_id: String,
    pub device_id: String,
    pub name: String,
    /// 只存哈希：用来验证手机带来的令牌，不保存明文。
    pub token_hash: String,
    pub push: Option<PushTarget>,
    #[serde(skip)]
    pub push_failed: bool,
}

struct PendingOffer {
    pairing_id: String,
    secret: String,
    expires_at: u64,
    failures: u32,
}

pub struct State {
    pub server_id: String,
    pub name: String,
    /// 服务端证书的 SHA-256（DER，小写 hex）。
    pub fingerprint: String,
    clipboard: SharedClipboard,
    clock: Mutex<ClipboardClock>,
    devices: Mutex<Vec<Device>>,
    devices_path: Option<std::path::PathBuf>,
    offer: Mutex<Option<PendingOffer>>,
}

#[derive(Default)]
struct ClipboardClock {
    order: Clock,
    generation: Option<u64>,
}

impl ClipboardClock {
    fn observe(&mut self, generation: u64, text: Option<&str>) -> Option<u64> {
        if self.generation != Some(generation) {
            self.generation = Some(generation);
            self.order.clear_current();
        }
        text.map(|text| self.order.note_local(&sha256_hex(text.as_bytes()), 0))
    }
}

impl State {
    pub fn new(
        server_id: String,
        name: String,
        fingerprint: String,
        clipboard: Box<dyn ClipboardPort>,
    ) -> Self {
        Self::with_devices(
            server_id,
            name,
            fingerprint,
            std::sync::Arc::new(Mutex::new(clipboard)),
            Vec::new(),
            None,
        )
    }

    pub fn persistent(
        server_id: String,
        name: String,
        fingerprint: String,
        clipboard: SharedClipboard,
        devices_path: std::path::PathBuf,
    ) -> Result<Self, String> {
        let devices = storage::load_devices(&devices_path)?;
        Ok(Self::with_devices(
            server_id,
            name,
            fingerprint,
            clipboard,
            devices,
            Some(devices_path),
        ))
    }

    fn with_devices(
        server_id: String,
        name: String,
        fingerprint: String,
        clipboard: SharedClipboard,
        devices: Vec<Device>,
        devices_path: Option<std::path::PathBuf>,
    ) -> Self {
        Self {
            server_id,
            name: sanitize_name(&name),
            fingerprint,
            clipboard,
            clock: Mutex::new(ClipboardClock::default()),
            devices: Mutex::new(devices),
            devices_path,
            offer: Mutex::new(None),
        }
    }

    fn clipboard(&self) -> std::sync::MutexGuard<'_, Box<dyn ClipboardPort>> {
        self.clipboard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn clock(&self) -> std::sync::MutexGuard<'_, ClipboardClock> {
        self.clock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn devices(&self) -> std::sync::MutexGuard<'_, Vec<Device>> {
        self.devices
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn offer_slot(&self) -> std::sync::MutexGuard<'_, Option<PendingOffer>> {
        self.offer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 开一个配对窗口，返回二维码里要放的文本。`endpoints` 是候选地址。
    pub fn open_offer(
        &self,
        endpoints: Vec<String>,
        ttl_seconds: u64,
        now_seconds: u64,
    ) -> Option<String> {
        let offer = pairing::Offer {
            server_id: self.server_id.clone(),
            name: self.name.clone(),
            endpoints,
            certificate_sha256: self.fingerprint.clone(),
            pairing_id: uuid_v4(),
            secret: random_token(),
            expires_at: now_seconds + ttl_seconds,
        };
        offer.validate().ok()?;
        *self.offer_slot() = Some(PendingOffer {
            pairing_id: offer.pairing_id.clone(),
            secret: offer.secret.clone(),
            expires_at: offer.expires_at,
            failures: 0,
        });
        Some(offer.to_uri())
    }

    pub fn close_offer(&self) {
        *self.offer_slot() = None;
    }

    pub fn offer_open(&self, now_seconds: u64) -> bool {
        self.offer_slot()
            .as_ref()
            .is_some_and(|offer| offer.expires_at >= now_seconds)
    }

    /// 已配对的设备列表（给菜单显示用）。
    pub fn paired_devices(&self) -> Vec<(String, String, bool)> {
        self.devices()
            .iter()
            .map(|device| {
                (
                    device.client_id.clone(),
                    device.name.clone(),
                    device.push.is_some(),
                )
            })
            .collect()
    }

    pub fn forget_device(&self, client_id: &str) -> Result<(), String> {
        let mut devices = self.devices();
        let mut next = devices.clone();
        next.retain(|device| device.client_id != client_id);
        self.save_devices(&next)?;
        *devices = next;
        Ok(())
    }

    fn save_devices(&self, devices: &[Device]) -> Result<(), String> {
        if let Some(path) = &self.devices_path {
            storage::save_devices(path, devices)?;
        }
        Ok(())
    }

    /// 采样本机可推送的条目。generation 用于取消旧条目的待重试推送。
    pub fn poll_local_copy(&self) -> (u64, Option<Value>) {
        let mut clipboard = self.clipboard();
        let text = clipboard.read().filter(|text| is_syncable_text(text));
        let generation = clipboard.generation();
        let mut clock = self.clock();
        let stamp = clock.observe(generation, text.as_deref());
        let profile = text.zip(stamp).and_then(|(text, stamp)| {
            if clock.order.is_received(&sha256_hex(text.as_bytes())) {
                return None;
            }
            let profile = build_profile(&text, stamp);
            body_fits(&profile).then_some(profile)
        });
        (generation, profile)
    }

    pub fn clipboard_generation(&self) -> u64 {
        self.clipboard().poll_generation()
    }

    pub fn can_push(&self, client_id: &str, target: &PushTarget, generation: u64) -> bool {
        self.clipboard().poll_generation() == generation
            && self
                .devices()
                .iter()
                .any(|device| device.client_id == client_id && device.push.as_ref() == Some(target))
    }

    pub fn note_push_result_if_current(&self, client_id: &str, target: &PushTarget, ok: bool) {
        if let Some(device) = self
            .devices()
            .iter_mut()
            .find(|device| device.client_id == client_id && device.push.as_ref() == Some(target))
        {
            device.push_failed = !ok;
        }
    }

    fn device_for_token(&self, token: &str) -> Option<Device> {
        if !is_valid_token(token) {
            return None;
        }
        let hash = sha256_hex(token.as_bytes());
        self.devices()
            .iter()
            .find(|device| pairing::constant_time_eq(device.token_hash.as_bytes(), hash.as_bytes()))
            .cloned()
    }
}

fn sanitize_name(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME)
        .collect();
    let trimmed = cleaned.trim().to_string();
    if trimmed.is_empty() {
        "CyIME 电脑".to_string()
    } else {
        trimmed
    }
}

/// 随机 UUID v4。不引入 uuid crate，只要格式对。
pub fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::getrandom(&mut bytes).is_err() {
        panic!("系统随机源不可用，无法生成设备 id");
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

/// 带 `stamp` 的 profile。字段与 v1 相同，多一个序号。
pub fn build_profile(text: &str, stamp: u64) -> Value {
    let mut profile = crate::profile::build_profile(text);
    profile["stamp"] = json!(stamp);
    profile
}

/// 从 `https://ip:port` 取端口。
pub fn port_of(origin: &str) -> Option<u16> {
    let rest = origin.strip_prefix("https://")?;
    let port = if let Some(after) = rest.strip_prefix('[') {
        after.split_once(']')?.1.strip_prefix(':')?
    } else {
        rest.rsplit_once(':')?.1
    };
    port.parse().ok()
}

/// 请求处理结果。目前只有响应；反向推送由上层观察剪贴板变化后调度（见 [`push`]）。
pub struct Outcome {
    pub response: http::Response,
}

impl Outcome {
    fn plain(response: http::Response) -> Self {
        Self { response }
    }
}

/// 方向开关。`send_enabled` = 电脑 → 手机，`receive_enabled` = 手机 → 电脑。
#[derive(Clone, Copy, Debug)]
pub struct Directions {
    pub send: bool,
    pub receive: bool,
}

/// v2 的路由。
///
/// `remote_ip` 是这条连接的对方地址，用来给 `POST /api/peer` 拼 origin
/// （手机只报端口和指纹，地址得从连接上取——与手机端 `WindowsPairingProtocol.registration` 一致）。
pub fn route(
    state: &State,
    request: &http::Request,
    directions: Directions,
    remote_ip: Option<&str>,
    now_seconds: u64,
) -> Outcome {
    if request.method == "POST" && request.path == "/api/pair" {
        return Outcome::plain(pair(state, request, now_seconds));
    }

    let Some(token) = bearer(request) else {
        return Outcome::plain(http::Response::error(401, "需要配对令牌"));
    };
    let Some(device) = state.device_for_token(&token) else {
        return Outcome::plain(http::Response::error(401, "配对已失效，请重新扫码"));
    };

    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/api/status") => Outcome::plain(status(state, &device, directions)),
        ("GET", "/api/clipboard") => pull(state, request, directions),
        ("PUT", "/api/clipboard") => push(state, request, directions),
        ("POST", "/api/peer") => Outcome::plain(register_peer(state, request, &device, remote_ip)),
        _ => Outcome::plain(http::Response::error(404, "没有这个地址")),
    }
}

fn bearer(request: &http::Request) -> Option<String> {
    let value = request.header("authorization")?;
    let token = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))?
        .trim();
    is_valid_token(token).then(|| token.to_string())
}

fn pair(state: &State, request: &http::Request, now_seconds: u64) -> http::Response {
    let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
        return http::Response::error(400, "请求体不是合法 JSON");
    };
    let Ok(parsed) = pairing::PairRequest::parse(&body) else {
        return http::Response::error(400, "配对请求格式不对");
    };

    let mut slot = state.offer_slot();
    {
        let Some(offer) = slot.as_mut() else {
            return http::Response::error(410, "没有打开的配对窗口，请在电脑上重新显示二维码");
        };
        if offer.expires_at < now_seconds {
            *slot = None;
            return http::Response::error(410, "二维码已过期，请重新显示");
        }
        if offer.pairing_id != parsed.pairing_id {
            return http::Response::error(400, "这不是当前二维码的配对请求");
        }
        if !pairing::constant_time_eq(offer.secret.as_bytes(), parsed.secret.as_bytes()) {
            // 同一个窗口连续猜错就作废，防暴力试。
            offer.failures += 1;
            if offer.failures >= 10 {
                *slot = None;
            }
            return http::Response::error(401, "配对密钥不正确");
        }
    }

    let mut devices = state.devices();
    let existing = devices
        .iter()
        .find(|device| device.client_id == parsed.client_id)
        .cloned();
    if existing.is_none() && devices.len() >= MAX_DEVICES {
        return http::Response::error(409, "这台电脑已配对足够多的设备");
    }

    let token = random_token();
    let device_id = existing
        .as_ref()
        .map(|device| device.device_id.clone())
        .unwrap_or_else(uuid_v4);
    let mut next = devices.clone();
    next.retain(|item| item.client_id != parsed.client_id);
    next.insert(
        0,
        Device {
            client_id: parsed.client_id.clone(),
            device_id: device_id.clone(),
            name: parsed.client_name.clone(),
            token_hash: sha256_hex(token.as_bytes()),
            // 重新配对时保留原来的推送目标：地址和令牌是手机给的，与本次配对无关。
            push: existing.and_then(|device| device.push),
            push_failed: false,
        },
    );
    if let Err(error) = state.save_devices(&next) {
        return http::Response::error(503, &error);
    }
    *devices = next;

    // 配对成功后窗口立即作废（与手机端 DeviceHost 一致）。
    *slot = None;

    http::Response::json(
        201,
        &pairing::pair_response(&state.server_id, &state.name, &device_id, &token),
    )
}

fn status(_state: &State, device: &Device, directions: Directions) -> http::Response {
    let status = json!({
        "v": 2,
        "connected": true,
        // 服务端视角：send = 电脑发给手机，receive = 电脑接收手机。
        "send_enabled": directions.send,
        "receive_enabled": directions.receive,
        "device_id": device.device_id,
        "push": device.push.is_some(),
        "push_pin": device.push.as_ref().map(|t| Value::from(t.fingerprint.clone())).unwrap_or(Value::Null),
        "push_port": device.push.as_ref().and_then(|t| port_of(&t.origin)).map(Value::from).unwrap_or(Value::Null),
        "push_failed": device.push_failed,
    });
    http::Response::json(200, &status)
}

/// 403 + `sync_paused`：客户端认这个信号，会暂停该方向而不是报错重试。
fn paused(directions: Directions, reason: &str) -> http::Response {
    http::Response::json(
        403,
        &json!({
            "v": 2,
            "sync_paused": true,
            "send_enabled": directions.send,
            "receive_enabled": directions.receive,
            "error": reason,
        }),
    )
}

fn pull(state: &State, request: &http::Request, directions: Directions) -> Outcome {
    if !directions.send {
        return Outcome::plain(paused(directions, "电脑已暂停电脑 → 手机方向"));
    }

    let mut clipboard = state.clipboard();
    let text = clipboard.read().filter(|text| is_syncable_text(text));
    let stamp = state
        .clock()
        .observe(clipboard.generation(), text.as_deref());
    drop(clipboard);
    let Some((text, stamp)) = text.zip(stamp) else {
        // 没有可同步内容：204。客户端据此不清空自己的剪贴板。
        return Outcome::plain(http::Response::empty(204));
    };

    let hash = sha256_hex(text.as_bytes());
    let profile = build_profile(&text, stamp);
    if !body_fits(&profile) {
        return Outcome::plain(http::Response::empty(204));
    }
    let etag = etag_for(&hash);

    if let Some(if_none_match) = request.header("if-none-match") {
        if etag_matches(if_none_match, &hash) {
            return Outcome::plain(http::Response::not_modified(etag));
        }
    }

    Outcome::plain(http::Response::json_with_etag(200, &profile, etag))
}

fn push(state: &State, request: &http::Request, directions: Directions) -> Outcome {
    if !directions.receive {
        return Outcome::plain(paused(directions, "电脑已暂停手机 → 电脑方向"));
    }

    let mut clipboard = state.clipboard();
    let current = clipboard.read().filter(|text| is_syncable_text(text));
    let start = clipboard.generation();

    let Ok(value) = serde_json::from_slice::<Value>(&request.body) else {
        return Outcome::plain(http::Response::error(400, "请求体不是合法 JSON"));
    };
    let text = match crate::profile::validate_incoming(&value) {
        Ok(text) => text,
        Err(crate::profile::IncomingError::TooLarge) => {
            return Outcome::plain(http::Response::error(413, "文本超过 64 KiB"))
        }
        Err(crate::profile::IncomingError::Malformed(message)) => {
            return Outcome::plain(http::Response::error(400, message))
        }
    };

    let hash = sha256_hex(text.as_bytes());
    let remote_stamp = value.get("stamp").and_then(Value::as_u64).unwrap_or(0);
    if remote_stamp >= i64::MAX as u64 {
        return Outcome::plain(http::Response::error(400, "stamp 越界"));
    }
    let mut clock = state.clock();
    clock.observe(start, current.as_deref());
    let mut next = clock.order.clone();
    let accept = next.accept(&hash, remote_stamp);
    let stamp = next.stamp_of(&hash).unwrap_or(remote_stamp);
    let profile = build_profile(&text, stamp);
    if !body_fits(&profile) {
        return Outcome::plain(http::Response::error(413, "文本转义后超过请求大小限制"));
    }
    let etag = etag_for(&hash);

    if accept {
        match clipboard.write_if_unchanged(start, &text) {
            WriteOutcome::Written | WriteOutcome::AlreadySame => {}
            WriteOutcome::Conflict => {
                return Outcome::plain(http::Response::error(409, "电脑剪贴板刚发生变化"))
            }
            WriteOutcome::Failed => {
                return Outcome::plain(http::Response::error(503, "电脑剪贴板正在使用中"))
            }
        }
    }
    clock.order = next;
    clock.generation = Some(clipboard.generation());

    // 已经收到的那条不再转发：多设备之间不会来回推（与手机端 ClipboardClock 同一规则）。
    Outcome::plain(http::Response::json_with_etag(200, &profile, etag))
}

fn register_peer(
    state: &State,
    request: &http::Request,
    device: &Device,
    remote_ip: Option<&str>,
) -> http::Response {
    let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
        return http::Response::error(400, "请求体不是合法 JSON");
    };
    let Some(object) = body.as_object() else {
        return http::Response::error(400, "请求体不是对象");
    };
    if object.get("v").and_then(Value::as_i64) != Some(2) {
        return http::Response::error(400, "协议版本不是 2");
    }
    let Some(device_id) = object.get("id").and_then(Value::as_str) else {
        return http::Response::error(400, "缺少 id");
    };
    if !pairing::is_valid_uuid(device_id) {
        return http::Response::error(400, "id 不是 UUID");
    }
    let Some(port) = object.get("port").and_then(Value::as_u64) else {
        return http::Response::error(400, "缺少 port");
    };
    if !(1..=65535).contains(&port) {
        return http::Response::error(400, "port 越界");
    }
    let Some(fingerprint) = object.get("fingerprint").and_then(Value::as_str) else {
        return http::Response::error(400, "缺少 fingerprint");
    };
    if !pairing::is_valid_fingerprint(fingerprint) {
        return http::Response::error(400, "fingerprint 格式不对");
    }
    let Some(token) = object.get("token").and_then(Value::as_str) else {
        return http::Response::error(400, "缺少 token");
    };
    if !is_valid_token(token) {
        return http::Response::error(400, "token 格式不对");
    }

    // 手机只报端口；地址必须来自这条连接，否则等于让手机自选转发目标。
    let Some(remote_ip) = remote_ip else {
        return http::Response::error(400, "无法确定来源地址");
    };
    let host = if remote_ip.contains(':') {
        format!("[{remote_ip}]")
    } else {
        remote_ip.to_string()
    };
    let origin = format!("https://{host}:{port}");
    if !pairing::is_local_origin(&origin) {
        return http::Response::error(400, "来源地址不是局域网地址");
    }

    let mut devices = state.devices();
    let mut next = devices.clone();
    let Some(stored) = next
        .iter_mut()
        .find(|item| item.client_id == device.client_id && item.token_hash == device.token_hash)
    else {
        return http::Response::error(409, "未知的配对设备");
    };
    stored.push = Some(PushTarget {
        device_id: device_id.to_string(),
        origin,
        fingerprint: fingerprint.to_string(),
        token: token.to_string(),
    });
    stored.push_failed = false;
    if let Err(error) = state.save_devices(&next) {
        return http::Response::error(503, &error);
    }
    *devices = next;

    http::Response::json(200, &json!({ "v": 2, "push": true }))
}

/// 记录一次推送结果，供 `/api/status` 的 `push_failed` 使用。
pub fn note_push_result(state: &State, client_id: &str, ok: bool) {
    let mut devices = state.devices();
    if let Some(device) = devices.iter_mut().find(|item| item.client_id == client_id) {
        device.push_failed = !ok;
    }
}

/// 所有登记过推送目标的设备。
pub fn push_targets(state: &State) -> Vec<(String, PushTarget)> {
    state
        .devices()
        .iter()
        .filter_map(|device| {
            device
                .push
                .clone()
                .map(|target| (device.client_id.clone(), target))
        })
        .collect()
}

/// 本机刚复制了 `text`：该推给哪些设备。
///
/// 如果这条其实是刚从别的设备收到的，就不推——避免多设备之间来回弹。
pub fn targets_for_local_copy(state: &State, text: &str) -> Vec<(String, PushTarget)> {
    let hash = sha256_hex(text.as_bytes());
    if state.clock().order.is_received(&hash) {
        return Vec::new();
    }
    push_targets(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_shape() {
        for _ in 0..32 {
            let id = uuid_v4();
            assert!(pairing::is_valid_uuid(&id), "{id}");
            assert_eq!(id.len(), 36);
            assert_eq!(&id[14..15], "4", "版本位");
        }
    }

    #[test]
    fn origin_port_extraction() {
        assert_eq!(port_of("https://192.168.1.5:18741"), Some(18741));
        assert_eq!(port_of("https://[::1]:18742"), Some(18742));
        assert_eq!(port_of("https://192.168.1.5"), None);
        assert_eq!(port_of("http://192.168.1.5:1"), None);
    }

    #[test]
    fn name_sanitization() {
        assert_eq!(sanitize_name("  溯洄的 MacBook  "), "溯洄的 MacBook");
        assert_eq!(sanitize_name(""), "CyIME 电脑");
        assert_eq!(sanitize_name("a\nb"), "ab");
        assert_eq!(sanitize_name(&"x".repeat(100)).chars().count(), MAX_NAME);
    }
}
