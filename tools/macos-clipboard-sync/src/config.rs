//! 配置：监听端口、v1 配对码和同步方向。存到 Application Support。

use std::fs;
use std::path::PathBuf;
use std::sync::RwLock;

use serde_json::{Map, Value};

pub const DEFAULT_PORT: u16 = 18740;
pub const DEFAULT_V2_PORT: u16 = 18742;
/// 配对码字母表：去掉容易看错的 0/O/1/I/L。
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
pub const CODE_LEN: usize = 24;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub port: u16,
    pub pairing_code: String,
    pub v1_enabled: bool,
    /// 电脑 → 手机：关掉后 GET 回 204（“没有可同步内容”），不影响手机 → 电脑。
    pub send_enabled: bool,
    pub v2_enabled: bool,
    pub v2_port: u16,
    pub v2_send_enabled: bool,
    pub v2_receive_enabled: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            pairing_code: generate_code(),
            v1_enabled: true,
            send_enabled: true,
            v2_enabled: false,
            v2_port: DEFAULT_V2_PORT,
            v2_send_enabled: true,
            v2_receive_enabled: true,
        }
    }
}

/// 生成符合安卓端约束的配对码（16–128 字符、无控制字符与空白）。
pub fn generate_code() -> String {
    let mut raw = [0u8; CODE_LEN];
    // getrandom 只在系统调用失败时返回 Err；此时用时间兜底，保证仍能启动。
    if getrandom::getrandom(&mut raw).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for (i, byte) in raw.iter_mut().enumerate() {
            *byte = ((nanos >> ((i % 16) * 8)) as u8).wrapping_add(i as u8);
        }
    }
    raw.iter()
        .map(|b| CODE_ALPHABET[(*b as usize) % CODE_ALPHABET.len()] as char)
        .collect()
}

pub fn config_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    home.join("Library")
        .join("Application Support")
        .join("CyIME-ClipboardSync")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

impl Config {
    /// 读配置；文件不存在时写一份新的。格式坏了就保留原文件、退回默认值，不静默覆盖。
    pub fn load_or_create() -> (Self, Option<String>) {
        let path = config_path();
        match fs::read(&path) {
            Ok(bytes) => match parse(&bytes) {
                Some(config) => (config, None),
                None => (
                    Config::default(),
                    Some(format!(
                        "配置文件无法解析，已改用默认设置：{}",
                        path.display()
                    )),
                ),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let config = Config::default();
                // 首次运行写不出配置不致命，但要让用户知道改设置会丢。
                let warning = config.save();
                (config, warning)
            }
            Err(error) => (
                Config::default(),
                Some(format!("读取配置失败（{error}），已改用默认设置")),
            ),
        }
    }

    pub fn save(&self) -> Option<String> {
        let dir = config_dir();
        if let Err(error) = fs::create_dir_all(&dir) {
            return Some(format!("无法创建配置目录（{error}）"));
        }
        let mut map = Map::new();
        map.insert("port".into(), Value::from(self.port));
        map.insert("pairingCode".into(), Value::from(self.pairing_code.clone()));
        map.insert("v1Enabled".into(), Value::from(self.v1_enabled));
        map.insert("sendEnabled".into(), Value::from(self.send_enabled));
        map.insert("v2Enabled".into(), Value::from(self.v2_enabled));
        map.insert("v2Port".into(), Value::from(self.v2_port));
        map.insert("v2SendEnabled".into(), Value::from(self.v2_send_enabled));
        map.insert(
            "v2ReceiveEnabled".into(),
            Value::from(self.v2_receive_enabled),
        );
        if let Err(error) = crate::v2::storage::store(&config_path(), &Value::Object(map), true) {
            return Some(format!("无法写入配置（{error}）"));
        }
        None
    }
}

fn parse(bytes: &[u8]) -> Option<Config> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let object = value.as_object()?;

    let port = |key, default| match object.get(key) {
        None => Some(default),
        Some(value) => u16::try_from(value.as_u64()?)
            .ok()
            .filter(|port| *port != 0),
    };
    let flag = |key, default| match object.get(key) {
        None => Some(default),
        Some(value) => value.as_bool(),
    };

    let pairing_code = match object.get("pairingCode") {
        None => generate_code(),
        Some(value) => {
            let code = value.as_str()?.trim();
            if !is_valid_code(code) {
                return None;
            }
            code.to_string()
        }
    };

    Some(Config {
        port: port("port", DEFAULT_PORT)?,
        pairing_code,
        v1_enabled: flag("v1Enabled", true)?,
        send_enabled: flag("sendEnabled", true)?,
        v2_enabled: flag("v2Enabled", false)?,
        v2_port: port("v2Port", DEFAULT_V2_PORT)?,
        v2_send_enabled: flag("v2SendEnabled", true)?,
        v2_receive_enabled: flag("v2ReceiveEnabled", true)?,
    })
}

/// 安卓端 `main.lua` 用 `#password` 判长度，Lua 的 `#` 是**字节数**；
/// 还要求 16–128 且不含控制字符或空白。这里必须按字节算，
/// 否则 43 个汉字（129 字节）会被本端接受、被手机直接拒掉。
pub fn is_valid_code(code: &str) -> bool {
    let bytes = code.len();
    (16..=128).contains(&bytes) && !code.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// 服务端运行时可改的配置。
pub struct SharedConfig(RwLock<Config>);

impl SharedConfig {
    pub fn new(config: Config) -> Self {
        Self(RwLock::new(config))
    }

    pub fn get(&self) -> Config {
        // 锁被 panic 污染时照常读：配置本身只是一份值，不会因此处于半改状态。
        self.0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 改一处后立刻落盘；返回给用户看的错误文案。
    pub fn update<F: FnOnce(&mut Config)>(&self, change: F) -> Option<String> {
        let mut guard = self
            .0
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        change(&mut guard);
        guard.save()
    }

    /// 应用必须能在下次启动继续使用的新设置。
    pub fn update_saved<F: FnOnce(&mut Config)>(&self, change: F) -> Result<(), String> {
        let mut guard = self
            .0
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut next = guard.clone();
        change(&mut next);
        if let Some(error) = next.save() {
            return Err(error);
        }
        *guard = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(text: &str) -> Option<Config> {
        parse(text.as_bytes())
    }

    #[test]
    fn default_code_satisfies_android_constraints() {
        for _ in 0..64 {
            let code = generate_code();
            assert!(is_valid_code(&code), "{code}");
            assert_eq!(code.len(), CODE_LEN);
        }
    }

    #[test]
    fn valid_code_bounds() {
        assert!(!is_valid_code(&"A".repeat(15)));
        assert!(is_valid_code(&"A".repeat(16)));
        assert!(is_valid_code(&"A".repeat(128)));
        assert!(!is_valid_code(&"A".repeat(129)));
        assert!(!is_valid_code("AAAAAAAAAAAAAAA "));
        assert!(!is_valid_code("AAAAAAAAAAAAAAA\tA"));
    }

    /// 长度按 UTF-8 字节算，与 main.lua 的 `#password` 一致。
    #[test]
    fn code_length_counts_bytes_not_characters() {
        // 43 个汉字 = 129 字节：手机端会直接拒绝，本端也不能接受。
        let cjk = "汉".repeat(43);
        assert_eq!(cjk.chars().count(), 43);
        assert_eq!(cjk.len(), 129);
        assert!(!is_valid_code(&cjk));

        // 16 个汉字 = 48 字节，在区间内。
        assert!(is_valid_code(&"汉".repeat(16)));
    }

    #[test]
    fn parse_keeps_explicit_values() {
        // 旧版本写出的 receiveEnabled 字段现在是未知字段，应被忽略而不是解析失败。
        let config = parse_str(
            r#"{"port":20000,"pairingCode":"0123456789ABCDEF","sendEnabled":false,"receiveEnabled":true}"#,
        )
        .unwrap();
        assert_eq!(config.port, 20000);
        assert_eq!(config.pairing_code, "0123456789ABCDEF");
        assert!(!config.send_enabled);
    }

    #[test]
    fn parse_defaults_missing_optional_fields() {
        let config = parse_str(r#"{"pairingCode":"0123456789ABCDEF"}"#).unwrap();
        assert_eq!(config.port, DEFAULT_PORT);
        assert!(config.send_enabled);
        assert!(config.v1_enabled);
        assert!(!config.v2_enabled);
        assert_eq!(config.v2_port, DEFAULT_V2_PORT);
        assert!(config.v2_send_enabled && config.v2_receive_enabled);
    }

    #[test]
    fn parse_rejects_bad_values() {
        assert!(parse_str("").is_none());
        assert!(parse_str("[]").is_none());
        assert!(parse_str(r#"{"port":0}"#).is_none());
        assert!(parse_str(r#"{"port":70000}"#).is_none());
        assert!(parse_str(r#"{"port":"18740"}"#).is_none());
        assert!(parse_str(r#"{"pairingCode":"short"}"#).is_none());
        assert!(parse_str(r#"{"sendEnabled":"yes"}"#).is_none());
    }
}
