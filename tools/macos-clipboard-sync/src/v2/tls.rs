//! v2 的 TLS：自签证书 + 指紋固定。
//!
//! 手机端的做法（`WindowsSecureTransport.kt`）：只认叶证书的 SHA-256，不看证书链、
//! 不看主机名；证书变了就当作“电脑换过了，重新配对”。这里两侧都照同一套来。
//!
//! 证书不放进 Keychain：v2 需要的是“一张能读出 DER 的证书 + 对应私钥”，
//! 证书和私钥一起存在 Application Support 中，指纹直接由 DER 算出来。

use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};

/// 生成一张自签证书，返回 (证书 DER, 私钥 DER, 指纹)。
pub fn generate_identity() -> (Vec<u8>, Vec<u8>, String) {
    try_generate_identity().expect("生成自签证书失败")
}

pub(super) fn try_generate_identity() -> Result<(Vec<u8>, Vec<u8>, String), rcgen::Error> {
    let generated = rcgen::generate_simple_self_signed(vec!["cyime".to_string()])?;
    let cert_der = generated.cert.der().to_vec();
    let key_der = generated.key_pair.serialize_der();
    let fingerprint = fingerprint_of(&cert_der);
    Ok((cert_der, key_der, fingerprint))
}

pub fn fingerprint_of(der: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(der);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 服务端 TLS 配置。只用于自己的那台手机，因此不要求客户端证书。
pub fn server_config(
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
) -> Result<Arc<rustls::ServerConfig>, String> {
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert_der)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
        )
        .map_err(|error| format!("证书与私钥不匹配：{error}"))?;
    Ok(Arc::new(config))
}

/// 只认这一张证书的校验器。与手机端的 `X509TrustManager` 行为一致：
/// 指纹不符直接拒绝，不看链、不看 SAN。
#[derive(Debug)]
pub struct PinnedCert {
    fingerprint: String,
}

impl PinnedCert {
    pub fn new(fingerprint: &str) -> Self {
        Self {
            fingerprint: fingerprint.to_ascii_lowercase(),
        }
    }
}

impl ServerCertVerifier for PinnedCert {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if fingerprint_of(end_entity) != self.fingerprint {
            return Err(rustls::Error::General("对端证书指纹不匹配".into()));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        // 直接列出 ring/aws-lc 都支持的常见签名算法。
        //
        // 不用 `rustls::crypto::ring::default_provider()`：0.23.48 起它因为“不支持后量子算法”
        // 被标了 deprecated，而这是局域网内自签证书的固定指纹校验，与后量子无关。
        // 只做“双方能挑出一个来”的声明，多列几个不影响。
        vec![
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ECDSA_NISTP521_SHA512,
            SignatureScheme::ED25519,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
        ]
    }
}

/// 客户端配置：固定 `fingerprint` 那张证书。
pub fn client_config(fingerprint: &str) -> Arc<rustls::ClientConfig> {
    let config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCert::new(fingerprint)))
        .with_no_client_auth();
    Arc::new(config)
}

/// 把 `https://ip:port` 里的主机取出来（不带端口、不带方括号）。
pub fn host_of(origin: &str) -> Option<String> {
    let rest = origin.strip_prefix("https://")?;
    if let Some(after) = rest.strip_prefix('[') {
        Some(after.split_once(']')?.0.to_string())
    } else {
        Some(rest.rsplit_once(':')?.0.to_string())
    }
}

/// 把 `https://ip:port` 里的主机解析成 rustls 的 ServerName。
pub fn server_name_for(origin: &str) -> Result<ServerName<'static>, String> {
    let host = host_of(origin).ok_or_else(|| "地址必须以 https:// 开头并且带端口".to_string())?;
    ServerName::try_from(host).map_err(|_| "对端地址不是合法 IP".to_string())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_identity_round_trips_into_a_server_config() {
        let (cert, key, fingerprint) = generate_identity();
        assert_eq!(fingerprint.len(), 64);
        assert_eq!(fingerprint, fingerprint_of(&cert));
        // 能配上 rustls 就说明证书与私钥是匹配的。
        server_config(cert, key).unwrap();
    }

    #[test]
    fn identity_is_stable_across_calls_only_if_reused() {
        // 两次生成应当得到不同证书——这提醒调用方必须持久化，否则每次启动指纹都变。
        let (_, _, first) = generate_identity();
        let (_, _, second) = generate_identity();
        assert_ne!(first, second);
    }

    #[test]
    fn host_extraction_drops_the_port() {
        assert_eq!(
            host_of("https://192.168.1.5:18741").as_deref(),
            Some("192.168.1.5")
        );
        assert_eq!(
            host_of("https://[fd00::1]:18742").as_deref(),
            Some("fd00::1")
        );
        assert_eq!(host_of("http://192.168.1.5:1"), None);
    }

    #[test]
    fn server_name_parsing() {
        assert!(server_name_for("https://192.168.1.5:18742").is_ok());
        assert!(server_name_for("https://[fd00::1]:18742").is_ok());
        assert!(server_name_for("http://192.168.1.5:18742").is_err());
    }

    #[test]
    fn port_extraction() {
        assert_eq!(port_of("https://192.168.1.5:18741"), Some(18741));
        assert_eq!(port_of("https://[fd00::1]:18742"), Some(18742));
        assert_eq!(port_of("https://192.168.1.5"), None);
    }

    #[test]
    fn pinning_rejects_a_different_certificate() {
        let (cert, _, fingerprint) = generate_identity();
        let verifier = PinnedCert::new(&fingerprint);
        let name = server_name_for("https://192.168.1.5:1").unwrap();
        assert!(verifier
            .verify_server_cert(
                &CertificateDer::from(cert.clone()),
                &[],
                &name,
                &[],
                UnixTime::since_unix_epoch(std::time::Duration::from_secs(1_700_000_000))
            )
            .is_ok());

        let (other, _, _) = generate_identity();
        assert!(verifier
            .verify_server_cert(
                &CertificateDer::from(other),
                &[],
                &name,
                &[],
                UnixTime::since_unix_epoch(std::time::Duration::from_secs(1_700_000_000))
            )
            .is_err());
    }
}
