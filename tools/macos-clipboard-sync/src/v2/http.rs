//! 极简 HTTP/1.1：够跑 v2 的那几个端点就行。
//!
//! 不给 v2 用 tiny_http 的原因：它的 TLS 支持要靠 openssl，而 macOS 上没有合适的
//! 系统 openssl 可用。这里是纯 Rust 的自解析，配合 rustls 就能端到端测试。
//!
//! 支持 keep-alive：手机每 2 秒轮询一次，每次都重新握手会白费电和流量。

use std::io::{self, BufRead, BufReader, Read, Write};

/// 请求行 + 头 + 体的上限。手机发来的 body 最多一两条 64 KiB 文本。
pub const MAX_HEAD_BYTES: usize = 16 * 1024;
pub const MAX_BODY_BYTES: usize = 256 * 1024;

#[derive(Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// 客户端是否希望保持连接。HTTP/1.1 默认保持。
    pub fn wants_keep_alive(&self) -> bool {
        match self.header("connection") {
            Some(value) => !value.eq_ignore_ascii_case("close"),
            None => true,
        }
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
    pub content_type: &'static str,
    pub etag: Option<String>,
}

impl Response {
    pub fn json(status: u16, value: &serde_json::Value) -> Self {
        Self {
            status,
            body: value.to_string().into_bytes(),
            content_type: "application/json; charset=utf-8",
            etag: None,
        }
    }

    pub fn json_with_etag(status: u16, value: &serde_json::Value, etag: String) -> Self {
        Self {
            status,
            body: value.to_string().into_bytes(),
            content_type: "application/json; charset=utf-8",
            etag: Some(etag),
        }
    }

    pub fn empty(status: u16) -> Self {
        Self {
            status,
            body: Vec::new(),
            content_type: "application/json; charset=utf-8",
            etag: None,
        }
    }

    pub fn not_modified(etag: String) -> Self {
        Self {
            status: 304,
            body: Vec::new(),
            content_type: "application/json; charset=utf-8",
            etag: Some(etag),
        }
    }

    pub fn error(status: u16, message: &str) -> Self {
        Self {
            status,
            body: serde_json::json!({ "error": message }).to_string().into_bytes(),
            content_type: "application/json; charset=utf-8",
            etag: None,
        }
    }
}

/// 读一个请求。连接正常关闭时返回 `Ok(None)`。
pub fn read_request<R: Read>(reader: &mut BufReader<R>) -> io::Result<Option<Request>> {
    let mut head = Vec::new();
    loop {
        let mut line = Vec::new();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            return if head.is_empty() {
                Ok(None)
            } else {
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, "请求头不完整"))
            };
        }
        head.extend_from_slice(&line);
        if head.len() > MAX_HEAD_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "请求头过大"));
        }
        if head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") {
            break;
        }
    }

    let text = String::from_utf8_lossy(&head).to_string();
    let mut lines = text.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();
    if method.is_empty() || target.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "请求行不完整"));
    }
    // 只取路径，丢掉查询串。
    let path = target.split('?').next().unwrap_or("").to_string();

    let mut headers = Vec::new();
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }

    let length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    if length > MAX_BODY_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "请求体过大"));
    }
    let mut body = vec![0u8; length];
    if length > 0 {
        reader.read_exact(&mut body)?;
    }

    Ok(Some(Request {
        method,
        path,
        headers,
        body,
    }))
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

pub fn write_response<W: Write>(writer: &mut W, response: &Response, keep_alive: bool) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", response.status, reason(response.status));
    // 304 与 204 不带 body。
    let has_body = response.status != 304 && response.status != 204;
    head.push_str(&format!("Content-Type: {}\r\n", response.content_type));
    head.push_str("Cache-Control: no-store\r\n");
    head.push_str(&format!(
        "Connection: {}\r\n",
        if keep_alive { "keep-alive" } else { "close" }
    ));
    if has_body || !response.body.is_empty() {
        head.push_str(&format!("Content-Length: {}\r\n", response.body.len()));
    } else {
        head.push_str("Content-Length: 0\r\n");
    }
    if let Some(etag) = &response.etag {
        head.push_str(&format!("ETag: {etag}\r\n"));
    }
    head.push_str("\r\n");
    writer.write_all(head.as_bytes())?;
    if has_body && !response.body.is_empty() {
        writer.write_all(&response.body)?;
    }
    writer.flush()
}

/// 响应头与体的轻量表示。
#[derive(Debug)]
pub struct RawResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// 客户端侧：读一个响应（我们向手机推送时用）。
pub fn read_response<R: Read>(reader: &mut BufReader<R>) -> io::Result<RawResponse> {
    let mut head = Vec::new();
    loop {
        let mut line = Vec::new();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "响应头不完整"));
        }
        head.extend_from_slice(&line);
        if head.len() > MAX_HEAD_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "响应头过大"));
        }
        if head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head).to_string();
    let mut lines = text.lines();
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "状态行不完整"))?;

    let mut headers = Vec::new();
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_lowercase(), value.trim().to_string()));
        }
    }

    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    if length > MAX_BODY_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "响应体过大"));
    }
    let mut body = vec![0u8; length];
    if length > 0 {
        reader.read_exact(&mut body)?;
    }
    Ok(RawResponse {
        status,
        headers,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &[u8]) -> Option<Request> {
        let mut reader = BufReader::new(raw);
        read_request(&mut reader).unwrap()
    }

    #[test]
    fn parses_request_with_body_and_query() {
        let raw = b"PUT /api/clipboard?x=1 HTTP/1.1\r\nHost: a\r\nContent-Length: 5\r\n\r\nhello";
        let request = parse(raw).unwrap();
        assert_eq!(request.method, "PUT");
        assert_eq!(request.path, "/api/clipboard");
        assert_eq!(request.body, b"hello");
        assert_eq!(request.header("content-length"), Some("5"));
        assert!(request.wants_keep_alive());
    }

    #[test]
    fn header_lookup_is_case_insensitive() {
        let raw = b"GET /x HTTP/1.1\r\nIf-None-Match: \"abc\"\r\n\r\n";
        let request = parse(raw).unwrap();
        assert_eq!(request.header("if-none-match"), Some("\"abc\""));
    }

    #[test]
    fn connection_close_is_detected() {
        let raw = b"GET /x HTTP/1.1\r\nConnection: close\r\n\r\n";
        assert!(!parse(raw).unwrap().wants_keep_alive());
    }

    #[test]
    fn eof_before_any_request_is_not_an_error() {
        let mut reader = BufReader::new(&b""[..]);
        assert!(read_request(&mut reader).unwrap().is_none());
    }

    #[test]
    fn oversized_head_is_rejected() {
        let mut raw = b"GET /x HTTP/1.1\r\n".to_vec();
        while raw.len() <= MAX_HEAD_BYTES {
            raw.extend_from_slice(b"X-Pad: 0123456789\r\n");
        }
        raw.extend_from_slice(b"\r\n");
        let mut reader = BufReader::new(&raw[..]);
        assert!(read_request(&mut reader).is_err());
    }

    #[test]
    fn oversized_body_is_rejected_before_allocating() {
        let raw = format!("PUT /x HTTP/1.1\r\nContent-Length: {}\r\n\r\n", MAX_BODY_BYTES + 1);
        let mut reader = BufReader::new(raw.as_bytes());
        assert!(read_request(&mut reader).is_err());
    }

    #[test]
    fn response_has_content_length_and_etag() {
        let response = Response::json_with_etag(200, &serde_json::json!({"a":1}), "\"h\"".into());
        let mut out = Vec::new();
        write_response(&mut out, &response, true).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("ETag: \"h\"\r\n"));
        assert!(text.contains("Connection: keep-alive\r\n"));
        assert!(text.ends_with("{\"a\":1}"));
    }

    #[test]
    fn not_modified_has_no_body() {
        let response = Response::not_modified("\"h\"".into());
        let mut out = Vec::new();
        write_response(&mut out, &response, false).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 304 Not Modified\r\n"));
        assert!(text.ends_with("\r\n\r\n"));
    }

    #[test]
    fn client_side_response_parsing() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        let mut reader = BufReader::new(&raw[..]);
        let response = read_response(&mut reader).unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"ok");
        assert!(response
            .headers
            .iter()
            .any(|(name, _)| name == "content-length"));
    }
}
