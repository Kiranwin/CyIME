//! 本机 TLS 身份与配对记录。私钥和令牌只在当前用户可读的文件中保存。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};

use super::{pairing, tls, uuid_v4, Device, MAX_DEVICES};

#[derive(Serialize, Deserialize)]
struct StoredIdentity {
    id: String,
    cert: String,
    key: String,
}

pub struct Identity {
    pub id: String,
    pub fingerprint: String,
    pub tls: Arc<rustls::ServerConfig>,
}

impl Identity {
    pub fn load_or_create(dir: &Path) -> Result<Self, String> {
        let path = dir.join("v2-identity.json");
        let result = (|| -> io::Result<Identity> {
            let stored: StoredIdentity = match fs::read(&path) {
                Ok(bytes) => serde_json::from_slice(&bytes)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let (cert, key, _) = tls::try_generate_identity().map_err(io::Error::other)?;
                    let stored = StoredIdentity {
                        id: uuid_v4(),
                        cert: STANDARD.encode(cert),
                        key: STANDARD.encode(key),
                    };
                    match store(&path, &stored, false) {
                        Ok(()) => stored,
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                            serde_json::from_slice(&fs::read(&path)?)?
                        }
                        Err(error) => return Err(error),
                    }
                }
                Err(error) => return Err(error),
            };
            if !pairing::is_valid_uuid(&stored.id) {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "设备 ID 无效"));
            }
            let decode = |text| STANDARD.decode(text).map_err(io::Error::other);
            let cert = decode(stored.cert)?;
            let key = decode(stored.key)?;
            let fingerprint = tls::fingerprint_of(&cert);
            let tls = tls::server_config(cert, key).map_err(io::Error::other)?;
            Ok(Identity {
                id: stored.id,
                fingerprint,
                tls,
            })
        })();
        result.map_err(|error| format!("无法加载 v2 身份：{error}"))
    }
}

pub(super) fn load_devices(path: &Path) -> Result<Vec<Device>, String> {
    let result = (|| -> io::Result<Vec<Device>> {
        let mut devices: Vec<Device> = match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut ids = std::collections::HashSet::new();
        if devices.len() > MAX_DEVICES
            || devices.iter().any(|device| {
                !pairing::is_valid_uuid(&device.client_id)
                    || !pairing::is_valid_uuid(&device.device_id)
                    || !pairing::is_valid_fingerprint(&device.token_hash)
                    || !ids.insert(device.client_id.as_str())
                    || device.push.as_ref().is_some_and(|target| {
                        !pairing::is_valid_uuid(&target.device_id)
                            || !pairing::is_local_origin(&target.origin)
                            || !pairing::is_valid_fingerprint(&target.fingerprint)
                            || !pairing::is_valid_token(&target.token)
                    })
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "配对记录格式无效",
            ));
        }
        for device in &mut devices {
            device.name = super::sanitize_name(&device.name);
        }
        Ok(devices)
    })();
    result.map_err(|error| format!("无法读取 v2 配对记录：{error}"))
}

pub(super) fn save_devices(path: &Path, devices: &[Device]) -> Result<(), String> {
    store(path, devices, true).map_err(|error| format!("无法保存 v2 配对记录：{error}"))
}

pub(crate) fn store<T: Serialize + ?Sized>(
    path: &Path,
    value: &T,
    replace: bool,
) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("缺少配置目录"))?;
    fs::create_dir_all(dir)?;
    let temp_path = dir.join(format!(".cyime-{}.tmp", uuid_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file: File = options.open(&temp_path)?;
    let result = (|| {
        serde_json::to_writer(&mut file, value)?;
        file.flush()?;
        file.sync_all()?;
        if replace {
            fs::rename(&temp_path, path)
        } else {
            fs::hard_link(&temp_path, path)
        }
    })();
    let _ = fs::remove_file(temp_path);
    result
}
