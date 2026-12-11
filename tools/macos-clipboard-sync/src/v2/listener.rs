//! v2 的 TLS 监听器：把 `route()` 接到真实 socket 上。
//!
//! 每个连接一个线程，TLS 握手后按 keep-alive 循环处理请求——手机每 2 秒轮询一次，
//! 每次都重新握手会白费电。
//!
//! 反向推送不在这里做：那是“电脑复制了新内容”触发的事件，由上层观察剪贴板变化后调度
//! （见 [`super::push`]）。请求处理里只回响应。

use std::io::BufReader;
use std::net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use socket2::{Domain, Protocol, Socket, Type};

use super::http;
use super::{route, Directions, State};

/// 从菜单改方向时用的开关。
#[derive(Debug)]
pub struct DirectionFlags {
    pub send: AtomicBool,
    pub receive: AtomicBool,
}

impl DirectionFlags {
    pub fn new(send: bool, receive: bool) -> Self {
        Self {
            send: AtomicBool::new(send),
            receive: AtomicBool::new(receive),
        }
    }

    pub fn snapshot(&self) -> Directions {
        Directions {
            send: self.send.load(Ordering::SeqCst),
            receive: self.receive.load(Ordering::SeqCst),
        }
    }
}

pub struct V2Server {
    pub port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl V2Server {
    /// 停止并释放端口。返回时监听套接字已关闭，可以立刻重绑同一端口。
    pub fn stop(self) {}
}

impl Drop for V2Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

const MAX_CONNECTIONS: usize = 32;

fn bind(port: u16) -> std::io::Result<TcpListener> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    // 停止后立刻重绑同一端口时，旧连接常还在 TIME_WAIT。
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    let addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into();
    let deadline = Instant::now() + Duration::from_millis(250);
    loop {
        match socket.bind(&addr) {
            Ok(()) => break,
            Err(error)
                if port != 0
                    && error.kind() == std::io::ErrorKind::AddrInUse
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
    socket.listen(64)?;
    Ok(socket.into())
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 在 `0.0.0.0:port` 上起 TLS 监听。`port` 传 0 时由系统分配，实际端口见 [`V2Server::port`]。
pub fn start(
    port: u16,
    state: Arc<State>,
    tls: Arc<rustls::ServerConfig>,
    directions: Arc<DirectionFlags>,
) -> Result<V2Server, String> {
    let listener = bind(port).map_err(|error| format!("无法监听端口 {port}：{error}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("无法设置非阻塞监听：{error}"))?;
    let actual = listener
        .local_addr()
        .map_err(|error| format!("无法读取监听地址：{error}"))?
        .port();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let thread = std::thread::Builder::new()
        .name("cyime-v2-http".into())
        .spawn(move || {
            let active = Arc::new(Mutex::new(Vec::<TcpStream>::new()));
            let mut workers = Vec::<JoinHandle<()>>::new();
            while !stop_flag.load(Ordering::SeqCst) {
                workers.retain(|worker| !worker.is_finished());
                match listener.accept() {
                    Ok((stream, address)) if workers.len() < MAX_CONNECTIONS => {
                        let state = Arc::clone(&state);
                        let tls = Arc::clone(&tls);
                        let directions = Arc::clone(&directions);
                        let stop = Arc::clone(&stop_flag);
                        let Ok(cancel) = stream.try_clone() else {
                            continue;
                        };
                        active.lock().unwrap().push(cancel);
                        let registry = Arc::clone(&active);
                        workers.push(std::thread::spawn(move || {
                            let _ = serve_connection(stream, state, tls, directions, stop);
                            registry
                                .lock()
                                .unwrap()
                                .retain(|socket| socket.peer_addr().ok() != Some(address));
                        }));
                    }
                    Ok(_) => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
            for stream in active.lock().unwrap().iter() {
                let _ = stream.shutdown(Shutdown::Both);
            }
            for worker in workers {
                let _ = worker.join();
            }
        })
        .map_err(|error| format!("无法启动 v2 服务线程：{error}"))?;

    Ok(V2Server {
        port: actual,
        stop,
        thread: Some(thread),
    })
}

/// 把 `(ServerConnection, TcpStream)` 包成可重复读写的对象。
///
/// rustls 0.23 的 `Connection` 没直接实现 `Read`/`Write`，要用 `Stream` 包一次；
/// 而 `Stream` 借用了两侧，不能同时持有读半边和写半边。每次调用临时建一个就行。
struct ConnIo {
    connection: rustls::ServerConnection,
    socket: TcpStream,
}

impl std::io::Read for ConnIo {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        rustls::Stream::new(&mut self.connection, &mut self.socket).read(buf)
    }
}

impl std::io::Write for ConnIo {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        rustls::Stream::new(&mut self.connection, &mut self.socket).write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        rustls::Stream::new(&mut self.connection, &mut self.socket).flush()
    }
}

fn serve_connection(
    mut stream: TcpStream,
    state: Arc<State>,
    tls: Arc<rustls::ServerConfig>,
    directions: Arc<DirectionFlags>,
    stop: Arc<AtomicBool>,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let remote_ip = stream.peer_addr().ok().map(|addr| addr.ip().to_string());

    let mut connection =
        rustls::ServerConnection::new(tls).map_err(|e| std::io::Error::other(e.to_string()))?;
    connection
        .complete_io(&mut stream)
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    let mut reader = BufReader::new(ConnIo {
        connection,
        socket: stream,
    });
    loop {
        let request = match http::read_request(&mut reader) {
            Ok(Some(request)) => request,
            Ok(None) => return Ok(()),
            Err(_) => return Ok(()),
        };
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }

        let keep_alive = request.wants_keep_alive();
        let outcome = objc_route(
            &state,
            &request,
            directions.snapshot(),
            remote_ip.as_deref(),
            now_seconds(),
        );

        http::write_response(reader.get_mut(), &outcome.response, keep_alive)?;
        if !keep_alive {
            return Ok(());
        }
    }
}

#[cfg(not(target_os = "macos"))]
use route as objc_route;

#[cfg(target_os = "macos")]
fn objc_route(
    state: &State,
    request: &http::Request,
    directions: Directions,
    remote_ip: Option<&str>,
    timestamp: u64,
) -> super::Outcome {
    objc2::rc::autoreleasepool(|_| route(state, request, directions, remote_ip, timestamp))
}
