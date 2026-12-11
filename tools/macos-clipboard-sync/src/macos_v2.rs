//! macOS v2 服务的生命周期、Bonjour 与配对二维码。

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CString};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use objc2::rc::{autoreleasepool, Retained};
use objc2::{msg_send, AnyThread};
use objc2_app_kit::NSImage;
use objc2_core_foundation::CGAffineTransform;
use objc2_core_image::{CIColor, CIContext, CIFilter, CIImage};
use objc2_foundation::{ns_string, NSData, NSPoint, NSRect, NSSize};

use cyime_clipboard_sync::config::{self, Config};
use cyime_clipboard_sync::net;
use cyime_clipboard_sync::server::SharedClipboard;
use cyime_clipboard_sync::v2::listener::{self, DirectionFlags, V2Server};
use cyime_clipboard_sync::v2::pairing::{self, MAX_ENDPOINTS};
use cyime_clipboard_sync::v2::push::{self, PUSH_RETRY_DELAYS_MS};
use cyime_clipboard_sync::v2::storage::Identity;
use cyime_clipboard_sync::v2::{PushTarget, State};

pub const OFFER_SECONDS: u64 = 120;

pub struct SecureSync {
    pub state: Arc<State>,
    pub directions: Arc<DirectionFlags>,
    pub port: u16,
    pub discovery_error: Option<String>,
    server: Option<V2Server>,
    advertisement: Option<Advertisement>,
    stopped: Arc<AtomicBool>,
    watcher: Option<JoinHandle<()>>,
}

impl SecureSync {
    pub fn start(config: &Config, clipboard: SharedClipboard) -> Result<Self, String> {
        let dir = config::config_dir();
        Self::start_in(config, clipboard, &dir)
    }

    fn start_in(
        config: &Config,
        clipboard: SharedClipboard,
        dir: &std::path::Path,
    ) -> Result<Self, String> {
        let identity = Identity::load_or_create(dir)?;
        let name = objc2_foundation::NSProcessInfo::processInfo()
            .hostName()
            .to_string();
        let state = Arc::new(State::persistent(
            identity.id,
            name,
            identity.fingerprint,
            clipboard,
            dir.join("v2-devices.json"),
        )?);
        let directions = Arc::new(DirectionFlags::new(
            config.v2_send_enabled,
            config.v2_receive_enabled,
        ));
        let server = listener::start(
            config.v2_port,
            Arc::clone(&state),
            identity.tls,
            Arc::clone(&directions),
        )?;
        let port = server.port;
        let (advertisement, discovery_error) = match Advertisement::start(&state, port) {
            Ok(advertisement) => (Some(advertisement), None),
            Err(error) => (None, Some(error)),
        };
        let stopped = Arc::new(AtomicBool::new(false));
        let watcher = {
            let state = Arc::clone(&state);
            let directions = Arc::clone(&directions);
            let stopped = Arc::clone(&stopped);
            thread::Builder::new()
                .name("cyime-v2-push".into())
                .spawn(move || watch_clipboard(&state, &directions, &stopped))
                .map_err(|error| format!("无法启动剪贴板监视：{error}"))?
        };
        Ok(Self {
            state,
            directions,
            port,
            discovery_error,
            server: Some(server),
            advertisement,
            stopped,
            watcher: Some(watcher),
        })
    }

    pub fn open_offer(&self) -> Option<String> {
        let mut addresses = net::ipv4_addresses();
        if let Some(primary) = net::primary_ipv4() {
            addresses.sort_by_key(|address| *address != primary);
        }
        let endpoints = addresses
            .into_iter()
            .map(|address| format!("https://{address}:{}", self.port))
            .filter(|origin| pairing::is_local_origin(origin))
            .take(MAX_ENDPOINTS)
            .collect();
        self.state
            .open_offer(endpoints, OFFER_SECONDS, now_seconds())
    }
}

impl Drop for SecureSync {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.state.close_offer();
        self.advertisement.take();
        self.server.take();
        // 网络操作在后台且有超时。停用后 watcher 不会发起下一次推送。
        if let Some(watcher) = self.watcher.take().filter(|watcher| watcher.is_finished()) {
            let _ = watcher.join();
        }
    }
}

fn now_seconds() -> u64 {
    cyime_clipboard_sync::v2::clock::now_ms() / 1000
}

struct Retry {
    attempts: usize,
    next: Instant,
}

fn watch_clipboard(state: &State, directions: &DirectionFlags, stopped: &AtomicBool) {
    let mut generation = None;
    let mut profile = None;
    let mut retries = HashMap::<(String, String), Retry>::new();
    while !stopped.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(350));
        if stopped.load(Ordering::SeqCst) {
            break;
        }
        let targets = cyime_clipboard_sync::v2::push_targets(state);
        if !directions.send.load(Ordering::SeqCst) || targets.is_empty() {
            retries.clear();
            continue;
        }
        let current_generation = state.clipboard_generation();
        if generation != Some(current_generation) {
            let (new_generation, new_profile) = autoreleasepool(|_| state.poll_local_copy());
            retries.clear();
            generation = Some(new_generation);
            profile = new_profile;
        }
        let Some((generation, profile)) = generation.zip(profile.as_ref()) else {
            continue;
        };
        retries.retain(|(id, token), _| {
            targets
                .iter()
                .any(|(client_id, target)| client_id == id && target.token == *token)
        });
        for (id, target) in targets {
            if stopped.load(Ordering::SeqCst) || !directions.send.load(Ordering::SeqCst) {
                break;
            }
            // 上一个设备可能刚等过网络。发送前再核对条目和授权是否仍然有效。
            if !state.can_push(&id, &target, generation) {
                continue;
            }
            let retry = retries
                .entry((id.clone(), target.token.clone()))
                .or_insert_with(|| Retry {
                    attempts: 0,
                    next: Instant::now(),
                });
            if retry.attempts >= PUSH_RETRY_DELAYS_MS.len() || retry.next > Instant::now() {
                continue;
            }
            attempt_push(state, &id, &target, profile, retry);
        }
    }
}

fn attempt_push(
    state: &State,
    id: &str,
    target: &PushTarget,
    profile: &serde_json::Value,
    retry: &mut Retry,
) {
    let response = push::push_profile(target, profile);
    let ok = response == Ok(200);
    state.note_push_result_if_current(id, target, ok);
    retry.attempts += 1;
    if ok || response.is_ok_and(push::is_permanent_failure) {
        retry.attempts = PUSH_RETRY_DELAYS_MS.len();
    } else if let Some(delay) = PUSH_RETRY_DELAYS_MS.get(retry.attempts) {
        retry.next = Instant::now() + Duration::from_millis(*delay);
    }
}

type ServiceRef = *mut c_void;
type RegisterReply = unsafe extern "C" fn(
    ServiceRef,
    u32,
    i32,
    *const c_char,
    *const c_char,
    *const c_char,
    *mut c_void,
);

extern "C" {
    fn DNSServiceRegister(
        service: *mut ServiceRef,
        flags: u32,
        interface: u32,
        name: *const c_char,
        kind: *const c_char,
        domain: *const c_char,
        host: *const c_char,
        port: u16,
        txt_len: u16,
        txt: *const c_void,
        callback: Option<RegisterReply>,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceRefDeallocate(service: ServiceRef);
}

struct Advertisement(NonNull<c_void>);

impl Advertisement {
    fn start(state: &State, port: u16) -> Result<Self, String> {
        let name = CString::new(state.name.as_str()).map_err(|error| error.to_string())?;
        let kind = CString::new("_cyime-clip._tcp").unwrap();
        let records = [
            "v=2".to_owned(),
            format!("id={}", state.server_id),
            "kind=windows".to_owned(),
            format!("name={}", state.name),
            format!("fp={}", state.fingerprint),
        ];
        let mut txt = Vec::new();
        for record in &records {
            txt.push(u8::try_from(record.len()).map_err(|_| "Bonjour TXT 条目过长")?);
            txt.extend_from_slice(record.as_bytes());
        }
        let mut reference = ptr::null_mut();
        // SAFETY: 所有参数在调用期间有效。Bonjour 会复制 TXT 字节，并写回一个独立的注册引用。
        let error = unsafe {
            DNSServiceRegister(
                &mut reference,
                0,
                0,
                name.as_ptr(),
                kind.as_ptr(),
                ptr::null(),
                ptr::null(),
                port.to_be(),
                txt.len() as u16,
                txt.as_ptr().cast(),
                None,
                ptr::null_mut(),
            )
        };
        if error == 0 {
            if let Some(reference) = NonNull::new(reference) {
                return Ok(Self(reference));
            }
        }
        Err(format!("Bonjour 广播无法启动（{error}）"))
    }
}

impl Drop for Advertisement {
    fn drop(&mut self) {
        // SAFETY: 仅在注册成功后持有此引用，由当前实例释放一次。
        unsafe { DNSServiceRefDeallocate(self.0.as_ptr()) };
    }
}

pub fn qr_image(uri: &str) -> Option<Retained<NSImage>> {
    // SAFETY: Core Image 内置过滤器接受 NSData 的 inputMessage 与下列图像运算。
    unsafe {
        let message = NSData::dataWithBytes_length(uri.as_ptr().cast(), uri.len());
        let filter = CIFilter::filterWithName(ns_string!("CIQRCodeGenerator"))?;
        let _: () = msg_send![&*filter, setValue: &*message, forKey: ns_string!("inputMessage")];
        let image = filter.outputImage()?.imageBySamplingNearest();
        let extent = image.extent();
        // 在二维码外增加四模块的白边，并按整数像素放大，避免模块边缘被插值。
        let quiet = 4.0;
        let scale = (390.0 / (extent.size.width + quiet * 2.0)).floor().max(1.0);
        let transform = CGAffineTransform {
            a: scale,
            b: 0.0,
            c: 0.0,
            d: scale,
            tx: quiet * scale,
            ty: quiet * scale,
        };
        let side = (extent.size.width + quiet * 2.0) * scale;
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(side, side));
        let white = CIImage::imageWithColor(&CIColor::colorWithRed_green_blue(1.0, 1.0, 1.0));
        let image = image
            .imageByApplyingTransform(transform)
            .imageByCompositingOverImage(&white);
        let bitmap = CIContext::context().createCGImage_fromRect(&image, frame)?;
        let image = NSImage::initWithCGImage_size(NSImage::alloc(), &bitmap, frame.size);
        image.setAccessibilityDescription(Some(ns_string!("CyIME 配对二维码")));
        Some(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{mpsc, Mutex};

    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
    use objc2_core_image::{CIDetector, CIDetectorTypeQRCode, CIQRCodeFeature};
    use objc2_foundation::NSString;
    use serde_json::{json, Value};

    use cyime_clipboard_sync::v2::{self, http, tls};

    use crate::clipboard::MacClipboard;

    #[test]
    fn core_image_qr_round_trips_pairing_uri() {
        let offer = pairing::Offer {
            server_id: cyime_clipboard_sync::v2::uuid_v4(),
            name: "测试 Mac".into(),
            endpoints: vec!["https://192.168.1.42:18742".into()],
            certificate_sha256: "a".repeat(64),
            pairing_id: cyime_clipboard_sync::v2::uuid_v4(),
            secret: pairing::random_token(),
            expires_at: now_seconds() + OFFER_SECONDS,
        };
        let uri = offer.to_uri();
        autoreleasepool(|_| {
            let image = qr_image(&uri).expect("Core Image should produce a QR image");
            // SAFETY: Use the raster representation and Core Image's built-in QR detector.
            unsafe {
                let raster = image
                    .CGImageForProposedRect_context_hints(ptr::null_mut(), None, None)
                    .unwrap();
                let ci_image = CIImage::initWithCGImage(CIImage::alloc(), &raster);
                let detector =
                    CIDetector::detectorOfType_context_options(CIDetectorTypeQRCode, None, None)
                        .unwrap();
                let features = detector.featuresInImage(&ci_image);
                assert_eq!(features.count(), 1);
                let feature = features
                    .objectAtIndex(0)
                    .downcast::<CIQRCodeFeature>()
                    .unwrap();
                assert_eq!(feature.messageString().unwrap().to_string(), uri);
            }
        });
    }

    #[test]
    fn native_service_pairs_and_pushes_a_real_pasteboard_change() {
        autoreleasepool(|_| {
            let dir = std::env::temp_dir().join(format!("cyime-native-{}", v2::uuid_v4()));
            let config = Config {
                v2_port: 0,
                ..Config::default()
            };
            let board = NSPasteboard::pasteboardWithUniqueName();
            let clipboard: SharedClipboard = Arc::new(Mutex::new(Box::new(
                MacClipboard::with_test_pasteboard(&board),
            )));
            let service = SecureSync::start_in(&config, clipboard, &dir).unwrap();
            assert!(
                service.discovery_error.is_none(),
                "{:?}",
                service.discovery_error
            );
            let uri = service
                .state
                .open_offer(
                    vec![format!("https://127.0.0.1:{}", service.port)],
                    OFFER_SECONDS,
                    now_seconds(),
                )
                .unwrap();
            let offer: Value = serde_json::from_slice(
                &URL_SAFE_NO_PAD
                    .decode(uri.split_once("&data=").unwrap().1)
                    .unwrap(),
            )
            .unwrap();
            let (status, paired) = request(
                &service,
                "POST",
                "/api/pair",
                "",
                &json!({
                    "v": 2, "pairing_id": offer["pairing_id"], "secret": offer["secret"],
                    "client_id": v2::uuid_v4(), "client_name": "测试手机", "client_kind": "android"
                }),
            );
            assert_eq!(status, 201);
            let token = paired["access_token"].as_str().unwrap();
            let (cert, key, fingerprint) = tls::generate_identity();
            let phone_tls = tls::server_config(cert, key).unwrap();
            let phone = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let phone_port = phone.local_addr().unwrap().port();
            let (send, receive) = mpsc::channel();
            let grant = pairing::random_token();
            let authorization = format!("Bearer {grant}");
            let phone_worker = thread::spawn(move || {
                let (mut socket, _) = phone.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(4)))
                    .unwrap();
                let mut connection = rustls::ServerConnection::new(phone_tls).unwrap();
                let stream = rustls::Stream::new(&mut connection, &mut socket);
                let mut reader = BufReader::new(stream);
                let request = http::read_request(&mut reader).unwrap().unwrap();
                assert_eq!(request.path, "/api/clipboard");
                assert_eq!(
                    request.header("authorization"),
                    Some(authorization.as_str())
                );
                http::write_response(
                    reader.get_mut(),
                    &http::Response::json(200, &json!({})),
                    false,
                )
                .unwrap();
                send.send(serde_json::from_slice::<Value>(&request.body).unwrap())
                    .unwrap();
            });
            let (status, _) = request(
                &service,
                "POST",
                "/api/peer",
                token,
                &json!({
                    "v": 2, "id": v2::uuid_v4(), "port": phone_port, "fingerprint": fingerprint, "token": grant
                }),
            );
            assert_eq!(status, 200);
            let local = "真实 Mac 剪贴板测试 🍎";
            board.clearContents();
            let string_type = unsafe { NSPasteboardTypeString };
            assert!(board.setString_forType(&NSString::from_str(local), string_type));
            let pushed = receive.recv_timeout(Duration::from_secs(5)).unwrap();
            phone_worker.join().unwrap();
            assert_eq!(pushed["text"], local);
            let remote = "模拟手机推送";
            let update = v2::build_profile(remote, pushed["stamp"].as_u64().unwrap() + 10);
            assert_eq!(
                request(&service, "PUT", "/api/clipboard", token, &update).0,
                200
            );
            assert_eq!(
                board.stringForType(string_type).unwrap().to_string(),
                remote
            );
            assert!(service.state.poll_local_copy().1.is_none());
            drop(service);
            // SAFETY: release an independent pasteboard created by this test.
            unsafe {
                let _: () = msg_send![&*board, releaseGlobally];
            }
            std::fs::remove_dir_all(dir).unwrap();
        });
    }

    fn request(
        service: &SecureSync,
        method: &str,
        path: &str,
        token: &str,
        payload: &Value,
    ) -> (u16, Value) {
        let mut socket = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let origin = format!("https://127.0.0.1:{}", service.port);
        let mut connection = rustls::ClientConnection::new(
            tls::client_config(&service.state.fingerprint),
            tls::server_name_for(&origin).unwrap(),
        )
        .unwrap();
        let mut stream = rustls::Stream::new(&mut connection, &mut socket);
        let body = payload.to_string();
        write!(stream, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        stream.flush().unwrap();
        let response = http::read_response(&mut BufReader::new(stream)).unwrap();
        (
            response.status,
            serde_json::from_slice(&response.body).unwrap(),
        )
    }
}
