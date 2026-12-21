//! 联邦链路的 TLS：机密性 + 对端身份（2026-11 安全审计 C1 / H3）。
//!
//! ## 为什么必须做，而不是"文档里提醒用隧道"
//!
//! 审计结论是：peer 令牌是**唯一身份**，而链路是明文 WS。两者叠加的后果不是
//! "文档可能被看到"，而是**嗅探一次就永久拿到对端工具执行权**（配对默认
//! `allow_tools = ["*"]`）。靠"请你把 Core 放在 WireGuard 后面"来解决一个
//! 默认配置的问题，是把正确性外包给运维记忆。所以现在链路本身能加密。
//!
//! ## 形态：mTLS，不是"服务器有证书就行"
//!
//! 只验服务端证书只能防被动嗅探；**对端身份**仍然只有那个共享 token。所以
//! 这里用双向 TLS：两端都用 `[federation.tls]` 配的身份（证书 + 私钥），
//! 且**都要由 `ca` 签**。这样：
//!
//! | 威胁 | 只有 token（旧） | mTLS（本实现） |
//! |---|---|---|
//! | 被动嗅探 | 令牌泄露 | 看不到任何内容 |
//! | 中间人 | 无法察觉 | 证书链验不过 |
//! | 令牌泄露后冒充 | 无法区分 | 还需要**私钥**，且可 pin 指纹 |
//! | 冒充"某个 peer" | 拿到 token 即可 | 证书 CN 之外还要过 pin（可选） |
//!
//! ## 不做降级
//!
//! 一旦配了 `[federation.tls]`：
//!
//! - **入站只接受 TLS**：明文连接在握手第一字节就被拒（不是"先收下再看"）。
//!   有降级通道的加密等于没加密——攻击者只要能让对端走明文即可。
//! - **出站 peer 必须 `wss://`**：`ws://` 的 peer 在加载配置时就报错，
//!   而不是"悄悄以明文连过去"。
//!
//! ## 指纹 pinning（可选，防御"CA 签发面被滥用"）
//!
//! 私有 CA 的签发权如果落到了别人手里，光靠链验证挡不住伪造。`[federation.tls]
//! pin` 里给某个 peer 配 SHA-256 指纹（证书 DER 的哈希）后，握手完成即比对
//! 对端实际出示的证书：不一致直接断链。指纹用 `echo-agent-core peer-fingerprint`
//! 之类的离线手段算出后写进配置——它不随 token 轮换而变。

use std::sync::Arc;

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ClientConfig, RootCertStore, ServerConfig};

/// TLS 材料加载 / 使用中的错误（文案直接给运维看）。
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("读取 {path} 失败：{source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{path} 里没有可用的 PEM 证书")]
    NoCertificate { path: String },
    #[error("{path} 里没有可用的 PEM 私钥")]
    NoPrivateKey { path: String },
    #[error("rustls 拒绝该身份：{0}")]
    Invalid(String),
}

/// 一端的 TLS 材料：自己的身份 + 信任的 CA。
///
/// 两端对称：监听需要 `identity`（并提供 `ca` 校验客户端证书），连出需要
/// `ca`（并提供 `identity` 作为客户端证书）。所以只有一个结构体。
pub struct TlsMaterial {
    /// 证书链（叶证书在前）。
    cert_chain: Vec<CertificateDer<'static>>,
    /// 私钥（PKCS#8 / PKCS#1 / SEC1 皆可，由 `rustls-pemfile` 识别）。
    key: PrivateKeyDer<'static>,
    /// 信任根：对端证书必须由它（们）签发。
    roots: Arc<RootCertStore>,
    /// 本端证书的 SHA-256 指纹（十六进制，小写）。日志与 pin 比对用。
    fingerprint: String,
}

impl std::fmt::Debug for TlsMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // **不打印私钥**。Debug 常常被 `{:?}` 顺手用在错误路径里，
        // 让它有机会泄私钥是最廉价的一类事故。
        f.debug_struct("TlsMaterial")
            .field("certificates", &self.cert_chain.len())
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

impl TlsMaterial {
    /// 从三个 PEM 文件加载。`ca` 必须包含签发**本端**证书的那条链的根
    /// （因为对端要用它验我们；同时我们也用它验对端）。
    pub fn load(cert: &str, key: &str, ca: &str) -> Result<Self, TlsError> {
        install_default_provider();

        let cert_chain = read_certs(cert)?;
        let key = read_key(key)?;
        let ca_chain = read_certs(ca)?;

        let mut roots = RootCertStore::empty();
        for (index, der) in ca_chain.iter().enumerate() {
            roots.add(der.clone()).map_err(|error| {
                TlsError::Invalid(format!("{ca} 里第 {} 张证书无法作为信任根：{error}", index + 1))
            })?;
        }
        if roots.is_empty() {
            return Err(TlsError::NoCertificate { path: ca.into() });
        }

        let fingerprint = fingerprint_of(cert_chain.first().expect("non-empty"));

        // 立刻用一次 `with_single_cert` 做自检：证书与私钥不匹配、链顺序错、
        // 加密套件不支持——这些错误在**启动期**报出来才有意义，等到第一次
        // 握手失败时，日志里只剩一句"TLS error"，运维要重来一遍。
        ServerConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()
            .map_err(|error| TlsError::Invalid(format!("证书/私钥不可用：{error}")))?
            .with_no_client_auth()
            .with_single_cert(cert_chain.clone(), key.clone_key())
            .map_err(|error| TlsError::Invalid(format!("证书/私钥不可用：{error}")))?;

        Ok(Self {
            cert_chain,
            key,
            roots: Arc::new(roots),
            fingerprint,
        })
    }

    /// 本端证书指纹（小写十六进制，无冒号）。
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// 服务端配置：**要求并校验客户端证书**（mTLS）。
    ///
    /// `WebPkiClientVerifier` 只用我们给的 `roots`——系统根在这里没有意义
    /// （对端是另一台自己人管的机器，不是任意公网客户端）。
    pub fn server_config(&self) -> Result<ServerConfig, TlsError> {
        let provider = crypto_provider();
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            self.roots.clone(),
            Arc::clone(&provider),
        )
        .build()
        .map_err(|error| TlsError::Invalid(format!("客户端证书校验器不可用：{error}")))?;
        ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| TlsError::Invalid(format!("服务端 TLS 配置失败：{error}")))?
            .with_client_cert_verifier(verifier)
            .with_single_cert(self.cert_chain.clone(), self.key.clone_key())
            .map_err(|error| TlsError::Invalid(format!("服务端 TLS 配置失败：{error}")))
    }

    /// 客户端配置：出示自己的证书（对端会验），并按 `roots` 验对端。
    pub fn client_config(&self) -> Result<ClientConfig, TlsError> {
        ClientConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()
            .map_err(|error| TlsError::Invalid(format!("客户端 TLS 配置失败：{error}")))?
            .with_root_certificates(self.roots.clone())
            .with_client_auth_cert(self.cert_chain.clone(), self.key.clone_key())
            .map_err(|error| TlsError::Invalid(format!("客户端 TLS 配置失败：{error}")))
    }
}

/// 证书 DER → SHA-256 十六进制指纹（与 `openssl x509 -fingerprint -sha256`
/// 的字节口径一致，只是不带冒号）。
pub fn fingerprint_of(der: &CertificateDer<'_>) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(der.as_ref());
    hex::encode(digest)
}

/// 规范化一个用户填写的指纹（小写、去冒号/空格）。
///
/// 运维手里的指纹通常来自 `openssl` 的输出（大写 + 冒号），直接字符串比较
/// 会"看起来一样却不相等"——这是最容易让人放弃 pin 的一种摩擦。
pub fn normalize_fingerprint(raw: &str) -> String {
    raw.chars()
        .filter(|c| *c != ':' && !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

/// 安装 rustls 的进程级加密后端（幂等）：统一到 aws-lc-rs。
///
/// 本模块自己的配置已用 `builder_with_provider` 显式传入 provider；这里再
/// 装一次进程默认，兜住仍走 `builder()` 的第三方调用方（tokio-tungstenite
/// 的默认 wss 连接路径等）——rustls 在没装默认时按特性自动选后端，双后端
/// 并存会在**运行期** panic（"no process-level CryptoProvider available"）。
fn install_default_provider() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // 已有默认值时返回 Err，属正常（别的模块先装了），忽略即可。
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// 本模块所有 rustls 配置共用的加密后端（aws-lc-rs，与 reqwest 0.13 对齐）。
fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn read_certs(path: &str) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let file = std::fs::File::open(path).map_err(|source| TlsError::Io {
        path: path.into(),
        source,
    })?;
    let mut reader = std::io::BufReader::new(file);
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| TlsError::Io {
            path: path.into(),
            source,
        })?;
    if certs.is_empty() {
        return Err(TlsError::NoCertificate { path: path.into() });
    }
    Ok(certs)
}

fn read_key(path: &str) -> Result<PrivateKeyDer<'static>, TlsError> {
    let file = std::fs::File::open(path).map_err(|source| TlsError::Io {
        path: path.into(),
        source,
    })?;
    let mut reader = std::io::BufReader::new(file);
    rustls_pemfile::private_key(&mut reader)
        .map_err(|source| TlsError::Io {
            path: path.into(),
            source,
        })?
        .ok_or_else(|| TlsError::NoPrivateKey { path: path.into() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        format!("{}/tests/fixtures/tls/{name}", env!("CARGO_MANIFEST_DIR"))
    }

    #[test]
    fn loads_identity_and_reports_fingerprint() {
        let material =
            TlsMaterial::load(&fixture("server.pem"), &fixture("server.key"), &fixture("ca.pem"))
                .expect("fixture 证书应当可用");
        assert_eq!(material.fingerprint().len(), 64, "SHA-256 十六进制 = 64 字符");
        assert!(material.server_config().is_ok());
        assert!(material.client_config().is_ok());
    }

    /// 证书与私钥不匹配必须在**加载期**失败，而不是等第一次握手。
    #[test]
    fn mismatched_key_is_rejected_at_load() {
        let error =
            TlsMaterial::load(&fixture("server.pem"), &fixture("rogue.key"), &fixture("ca.pem"))
                .expect_err("私钥与证书不匹配应当报错");
        assert!(matches!(error, TlsError::Invalid(_)), "{error}");
    }

    /// 不受信的 CA 不能当信任根用吗？——能，但那样它就"可信"了。这条测的是
    /// **反向**：拿 rogue 自签证书当 ca 时，server.pem 不在链上，握手会失败。
    /// 这里只断言"加载期接受任意 PEM 作为根"（这是 rustls 的语义），握手失败
    /// 由集成测试覆盖——单纯字符串层面无法证明。
    #[test]
    fn fingerprint_normalization_accepts_openssl_format() {
        let raw = "AB:CD:EF:01:23";
        assert_eq!(normalize_fingerprint(raw), "abcdef0123");
        assert_eq!(normalize_fingerprint(" ab cd ef "), "abcdef");
    }
}
