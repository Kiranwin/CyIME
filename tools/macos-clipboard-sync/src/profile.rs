//! v1 剪贴板条目：和安卓 `ClipboardProfile` / 电脑端 protocol/clipboard-v1 同一份 JSON 形状。

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// 安卓插件（main.lua）的 MAX_TEXT。
pub const MAX_TEXT_BYTES: usize = 65_536;
/// 安卓插件读响应体时的 MAX_BODY；请求体也按这个上限收。
pub const MAX_BODY_BYTES: usize = 262_144;

/// 双方约定的本机标识，出现在 profile.source 里，≤128 字符。
pub const SOURCE: &str = "CyIME-macOS";

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 安卓端能被接收的文本：非空、非全空白、无 NUL、≤64 KiB。
pub fn is_syncable_text(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_TEXT_BYTES
        && !text.contains('\0')
        && !text.chars().all(is_host_whitespace)
}

/// 宿主（Kotlin/JVM）认为的空字符。
///
/// 安卓会话用的是 Kotlin 的 `remote.text.isNotBlank()`，而 Kotlin 的 `Char.isWhitespace()`
/// 是 `Character.isWhitespace(c) || Character.isSpaceChar(c)`——两个并集，不是单一个。
/// 不能直接用 Rust 的 `char::is_whitespace()`（Unicode White_Space），双向都有差集：
///
/// - `U+001C`–`U+001F`：Kotlin 算空白，White_Space 不算。全由它们组成的文本会被发到手机，
///   然后在 `isNotBlank()` 被拒，手机反复重试同一条。
/// - `U+0085`：White_Space 算，Kotlin 不算。误判会 400 拒掉手机真能发的文本。
///
/// 下面直接按并集列出，不依赖工具链的 Unicode 版本。
fn is_host_whitespace(c: char) -> bool {
    matches!(c,
        '\u{0009}'..='\u{000D}'
        | '\u{001C}'..='\u{001F}'
        | '\u{0020}'
        | '\u{00A0}'
        | '\u{1680}'
        | '\u{2000}'..='\u{200A}'
        | '\u{2028}'
        | '\u{2029}'
        | '\u{202F}'
        | '\u{205F}'
        | '\u{3000}')
}

/// 组装 GET 响应里的 profile。调用前必须已通过 [is_syncable_text]。
pub fn build_profile(text: &str) -> Value {
    let bytes = text.as_bytes();
    let mut map = Map::new();
    map.insert("type".into(), Value::from("text"));
    map.insert("hash".into(), Value::from(sha256_hex(bytes)));
    map.insert("text".into(), Value::from(text));
    map.insert("has_data".into(), Value::from(false));
    // 安卓端要求 data_name 为 nil；写 null 在 Lua 侧同样解成 nil。
    map.insert("data_name".into(), Value::Null);
    map.insert("size".into(), Value::from(bytes.len() as u64));
    map.insert("source".into(), Value::from(SOURCE));
    Value::Object(map)
}

/// PUT 请求体的校验结果。
#[derive(Debug, PartialEq, Eq)]
pub enum IncomingError {
    /// 结构不符、hash/size 对不上、空白文本、含 NUL —— 客户端可以修，回 400。
    Malformed(&'static str),
    /// 文本超过 64 KiB —— 回 413。
    TooLarge,
}

/// 校验手机 PUT 过来的 profile，返回要写入剪贴板的文本。
///
/// 与安卓端 `validProfile` / `WindowsPairingProtocol.profile` 保持同一套判定：
/// type=text、has_data=false、data_name 缺省或 null、hash 与 size 必须匹配实际字节。
pub fn validate_incoming(body: &Value) -> Result<String, IncomingError> {
    let object = body
        .as_object()
        .ok_or(IncomingError::Malformed("请求体不是 JSON 对象"))?;

    match object.get("type") {
        Some(Value::String(kind)) if kind == "text" => {}
        Some(_) => return Err(IncomingError::Malformed("type 必须是 text")),
        None => return Err(IncomingError::Malformed("缺少 type")),
    }

    match object.get("has_data") {
        None | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => return Err(IncomingError::Malformed("首版不收附件")),
        Some(_) => return Err(IncomingError::Malformed("has_data 必须是布尔值")),
    }

    match object.get("data_name") {
        None | Some(Value::Null) => {}
        Some(_) => return Err(IncomingError::Malformed("首版不收附件")),
    }

    let text = match object.get("text") {
        Some(Value::String(text)) => text.as_str(),
        Some(_) => return Err(IncomingError::Malformed("text 必须是字符串")),
        None => return Err(IncomingError::Malformed("缺少 text")),
    };

    if text.len() > MAX_TEXT_BYTES {
        return Err(IncomingError::TooLarge);
    }
    if text.contains('\0') {
        return Err(IncomingError::Malformed("text 含 NUL"));
    }
    if is_all_whitespace(text) {
        return Err(IncomingError::Malformed("text 为空白"));
    }

    let size = match object.get("size") {
        Some(value) => json_integer(value).ok_or(IncomingError::Malformed("size 必须是非负整数"))?,
        None => return Err(IncomingError::Malformed("缺少 size")),
    };
    if size != text.len() as u64 {
        return Err(IncomingError::Malformed("size 与实际字节数不符"));
    }

    let hash = match object.get("hash") {
        Some(Value::String(hash)) => hash.as_str(),
        Some(_) => return Err(IncomingError::Malformed("hash 必须是字符串")),
        None => return Err(IncomingError::Malformed("缺少 hash")),
    };
    if !hash.eq_ignore_ascii_case(&sha256_hex(text.as_bytes())) {
        return Err(IncomingError::Malformed("hash 与文本不符"));
    }

    Ok(text.to_string())
}

/// 全空白判定，与 `is_syncable_text` 用同一套宿主规则。
fn is_all_whitespace(text: &str) -> bool {
    text.chars().all(is_host_whitespace)
}

/// 把 JSON 数字读成非负整数。
///
/// 安卓端的 JSON 由 LuaJ 数字（double 语义）和 Kotlin 两边拼出来：整数通常写成 `38`，
/// 但不同版本/不同路径也可能写出 `38.0`。只要值是整的、非负，就接受。
fn json_integer(value: &Value) -> Option<u64> {
    if let Some(value) = value.as_u64() {
        return Some(value);
    }
    let float = value.as_f64()?;
    if float < 0.0 || float > u64::MAX as f64 || float.fract() != 0.0 {
        return None;
    }
    Some(float as u64)
}

/// 带引号的 ETag，同时接受裸 hash、`W/` 前缀和引号。
pub fn etag_for(hash: &str) -> String {
    format!("\"{hash}\"")
}

pub fn etag_matches(header: &str, hash: &str) -> bool {
    let value = header.trim();
    let value = value.strip_prefix("W/").unwrap_or(value);
    let value = value.trim_matches('"');
    value.eq_ignore_ascii_case(hash)
}

/// 序列化后的 profile 是否还在安卓端 `MAX_BODY` 以内。
///
/// 文本 64 KiB 上限是按原始 UTF-8 字节算的，但 JSON 转义后会变大（控制字符是 `\u00XX`，六字节一个），
/// 超过 256 KiB 时安卓 `readProfile` 会直接判失败，所以发送前必须按编码后的长度再卡一次。
pub fn body_fits(profile: &Value) -> bool {
    profile.to_string().len() <= MAX_BODY_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn build_profile_shape_matches_android_expectations() {
        let profile = build_profile("中文\n😀");
        assert_eq!(profile["type"], "text");
        assert_eq!(profile["has_data"], false);
        assert!(profile["data_name"].is_null());
        assert_eq!(profile["size"], "中文\n😀".len() as u64);
        assert_eq!(profile["hash"], sha256_hex("中文\n😀".as_bytes()));
        assert_eq!(profile["source"], SOURCE);
    }

    #[test]
    fn whitespace_and_nul_are_not_syncable() {
        assert!(is_syncable_text("hello"));
        assert!(!is_syncable_text(""));
        assert!(!is_syncable_text("   \n\t"));
        assert!(!is_syncable_text("a\0b"));
        assert!(!is_syncable_text(&"x".repeat(MAX_TEXT_BYTES + 1)));
        assert!(is_syncable_text(&"x".repeat(MAX_TEXT_BYTES)));
    }

    /// 只由空白组成的文本必须当作“无可同步内容”，而且要用宿主那套空白定义：
    /// 差集两个方向都会出事——漏发会让手机反复重试，多发会让本端误拒手机的文本。
    #[test]
    fn whitespace_follows_host_definition() {
        // 两边都算空白。
        for text in [" ", "\t\n\r", "\u{000B}\u{000C}", "\u{3000}", "\u{2028}", "\u{205F}"] {
            assert!(!is_syncable_text(text), "{text:?} 应不可同步");
        }
        // Kotlin 的 isWhitespace 是 isWhitespace ∪ isSpaceChar：这些在手机侧算空白。
        for text in ["\u{001C}", "\u{001D}", "\u{001E}", "\u{001F}"] {
            assert!(!is_syncable_text(text), "{text:?} 宿主算空白，不能发");
        }
        for text in ["\u{00A0}", "\u{2007}", "\u{202F}"] {
            assert!(!is_syncable_text(text), "{text:?} Zs 类空白，宿主算空白");
        }
        // U+0085 既是 White_Space 又不是 Zs，Kotlin 不算空白：不能误拒。
        assert!(is_syncable_text("\u{0085}"), "U+0085 宿主不算空白，应允许");
        // 含非空白字符就算正常内容。
        assert!(is_syncable_text("\u{3000}x"));
        assert!(is_syncable_text("\u{00A0}x"));
    }

    fn body(text: &str) -> Value {
        serde_json::json!({
            "type": "text",
            "hash": sha256_hex(text.as_bytes()),
            "text": text,
            "has_data": false,
            "size": text.len() as u64,
            "source": "CyIME-Android",
            "data_name": null,
        })
    }

    #[test]
    fn valid_incoming_round_trips() {
        let text = "手机：中文\n换行 😀\r\n第二行";
        assert_eq!(validate_incoming(&body(text)), Ok(text.to_string()));
    }

    #[test]
    fn has_data_and_data_name_absent_are_accepted() {
        let mut value = body("hi");
        value.as_object_mut().unwrap().remove("has_data");
        value.as_object_mut().unwrap().remove("data_name");
        assert_eq!(validate_incoming(&value), Ok("hi".to_string()));
    }

    #[test]
    fn rejects_malformed() {
        assert!(matches!(
            validate_incoming(&serde_json::json!([])),
            Err(IncomingError::Malformed(_))
        ));
        assert!(matches!(
            validate_incoming(&serde_json::json!({})),
            Err(IncomingError::Malformed(_))
        ));

        let mut wrong_type = body("hi");
        wrong_type["type"] = serde_json::json!("html");
        assert!(validate_incoming(&wrong_type).is_err());

        let mut wrong_hash = body("hi");
        wrong_hash["hash"] = serde_json::json!("deadbeef");
        assert!(validate_incoming(&wrong_hash).is_err());

        let mut wrong_size = body("hi");
        wrong_size["size"] = serde_json::json!(3);
        assert!(validate_incoming(&wrong_size).is_err());

        let mut with_data = body("hi");
        with_data["has_data"] = serde_json::json!(true);
        assert!(validate_incoming(&with_data).is_err());

        let nul = body("a\0b");
        assert!(validate_incoming(&nul).is_err());

        let blank = body("  \n ");
        assert!(validate_incoming(&blank).is_err());
    }

    #[test]
    fn oversized_is_reported_separately() {
        let big = "x".repeat(MAX_TEXT_BYTES + 1);
        assert_eq!(validate_incoming(&body(&big)), Err(IncomingError::TooLarge));
    }

    #[test]
    fn etag_forms() {
        let hash = "abc123";
        assert_eq!(etag_for(hash), "\"abc123\"");
        assert!(etag_matches("\"abc123\"", hash));
        assert!(etag_matches("abc123", hash));
        assert!(etag_matches("W/\"ABC123\"", hash));
        assert!(!etag_matches("\"other\"", hash));
        assert!(!etag_matches("", hash));
    }

    #[test]
    fn integral_size_accepts_float_form() {
        // 安卓端不同路径可能把 38 写成 38.0；只要值与文本字节数一致就收。
        let mut value = body("hi");
        value["size"] = serde_json::json!(2.0);
        assert_eq!(validate_incoming(&value), Ok("hi".to_string()));

        value["size"] = serde_json::json!(2.5);
        assert!(validate_incoming(&value).is_err());

        value["size"] = serde_json::json!(-2);
        assert!(validate_incoming(&value).is_err());
    }

    #[test]
    fn encoded_body_limit_catches_control_character_inflation() {
        // 普通文字远低于上限。
        assert!(body_fits(&build_profile(&"中".repeat(MAX_TEXT_BYTES / 3))));
        // 控制字符 \u0001 转义成六字节，64 KiB 原文会膨胀到约 393 KiB。
        let explosive = "\u{1}".repeat(MAX_TEXT_BYTES);
        assert!(is_syncable_text(&explosive), "原始字节数在限内");
        assert!(!body_fits(&build_profile(&explosive)), "但编码后超出 MAX_BODY");
    }
}
