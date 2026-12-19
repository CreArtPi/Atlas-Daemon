//! `.atlas` 插件包签名校验（FR-PLG-16：关闭/警告/强制三档、信任根、吊销列表、签名时间戳与过期）。
//!
//! 方案（原型）：
//! - 算法 Ed25519（`ed25519-dalek` 3.0，`verify_strict`）；公钥本身作为密钥标识（64 位十六进制）；
//! - 签名消息 = `b"atlas.atlas-package.v1\0"` + manifest 规范 YAML 长度（u32 BE）+ 规范 YAML +
//!   载荷长度（u32 BE）+ 载荷；签名覆盖 manifest 与载荷（规范化文本，编解码往返不变）；
//! - 签名块随 `.atlas` v2 容器保存（`public_key` 32 + `signature` 64 + `signed_at` u64 + `expires_at` u64，
//!   均为大端；`expires_at == 0` 表示永不过期）；
//! - 校验顺序：验签 → 吊销 → 过期 → 签发时间（允许 300 秒时钟偏差）→ 信任根；
//! - 策略：`off` 不校验；`warn` 未受信任/无效时告警但仍加载；`enforce` 要求"签名有效且公钥在信任根中"，
//!   否则拒绝加载。**默认级别文档未定义，本原型取 `warn`**（FR-PLG-16 待定稿）；
//! - 信任根/吊销列表仍为 `trusted <hex>` / `revoked <hex>` 文本；支持本地文件或 `http(s)://` URL：
//!   URL 经系统 `curl` 拉取（超时 5s、≤256 KiB）并缓存到 `<cache_dir>/{trust|revocation}-<哈希>.txt`；
//!   缓存带拉取时间（`.meta`），在 TTL（默认 3600s，可配）内直接复用；拉取失败时若存在缓存则回退并告警；
//!   无缓存且拉取失败 → 明确错误（FR-PLG-16 的信任根配置与吊销列表拉取/缓存）。

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

use crate::manifest::{PluginError, PluginManifest};

/// 签名域分隔前缀（避免签名被其它用途复用）。
pub const SIGNING_DOMAIN: &[u8] = b"atlas.atlas-package.v1\0";
/// 允许的签发时间超前量（秒）。
pub const CLOCK_SKEW_SECONDS: u64 = 300;
/// 信任根/吊销列表拉取缓存默认 TTL（秒）。
pub const DEFAULT_TRUST_CACHE_TTL_SECONDS: u64 = 3600;
/// 信任根/吊销列表拉取大小上限（字节）。
pub const MAX_TRUST_SOURCE_BYTES: usize = 256 * 1024;
/// 信任根/吊销列表拉取超时（秒）。
pub const TRUST_FETCH_TIMEOUT_SECONDS: u64 = 5;
/// Ed25519 公钥长度。
pub const PUBLIC_KEY_LEN: usize = 32;
/// Ed25519 签名长度。
pub const SIGNATURE_LEN: usize = 64;

/// 当前 Unix 秒（系统时钟异常时返回 0）。
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// `.atlas` 包内的签名块内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageSignature {
    pub public_key: [u8; PUBLIC_KEY_LEN],
    pub signature: [u8; SIGNATURE_LEN],
    pub signed_at: u64,
    pub expires_at: u64,
}

impl PackageSignature {
    /// 公钥（密钥标识）的十六进制表示。
    pub fn public_key_hex(&self) -> String {
        public_key_hex(&self.public_key)
    }

    /// 签名块序列化：版本(1) + 算法(1) + 公钥(32) + 签名(64) + signed_at(8) + expires_at(8) = 114 字节。
    pub fn encode(&self) -> [u8; 114] {
        let mut out = [0u8; 114];
        out[0] = crate::package::SIGNATURE_BLOCK_VERSION;
        out[1] = crate::package::SIGNATURE_ALG_ED25519;
        out[2..34].copy_from_slice(&self.public_key);
        out[34..98].copy_from_slice(&self.signature);
        out[98..106].copy_from_slice(&self.signed_at.to_be_bytes());
        out[106..114].copy_from_slice(&self.expires_at.to_be_bytes());
        out
    }

    /// 反序列化签名块（校验版本/算法）。
    pub fn decode(bytes: &[u8]) -> Result<Self, PluginError> {
        if bytes.len() != 114 {
            return Err(PluginError::Package(format!(
                "签名块长度应为 114 字节，得到 {}",
                bytes.len()
            )));
        }
        if bytes[0] != crate::package::SIGNATURE_BLOCK_VERSION {
            return Err(PluginError::Package(format!(
                "不支持的签名块版本 {}（期望 {}）",
                bytes[0],
                crate::package::SIGNATURE_BLOCK_VERSION
            )));
        }
        if bytes[1] != crate::package::SIGNATURE_ALG_ED25519 {
            return Err(PluginError::Package(format!(
                "不支持的签名算法 {}（期望 Ed25519 = {}）",
                bytes[1],
                crate::package::SIGNATURE_ALG_ED25519
            )));
        }
        let mut public_key = [0u8; PUBLIC_KEY_LEN];
        public_key.copy_from_slice(&bytes[2..34]);
        let mut signature = [0u8; SIGNATURE_LEN];
        signature.copy_from_slice(&bytes[34..98]);
        let mut signed_at_bytes = [0u8; 8];
        signed_at_bytes.copy_from_slice(&bytes[98..106]);
        let mut expires_at_bytes = [0u8; 8];
        expires_at_bytes.copy_from_slice(&bytes[106..114]);
        Ok(Self {
            public_key,
            signature,
            signed_at: u64::from_be_bytes(signed_at_bytes),
            expires_at: u64::from_be_bytes(expires_at_bytes),
        })
    }
}

/// 待签名/验签的规范消息：域分隔 + manifest 规范 YAML + 载荷（带长度前缀，避免歧义）。
pub fn signing_message(manifest: &PluginManifest, payload: &[u8]) -> Vec<u8> {
    let manifest_bytes = manifest.to_yaml().into_bytes();
    let mut message =
        Vec::with_capacity(SIGNING_DOMAIN.len() + 4 + manifest_bytes.len() + 4 + payload.len());
    message.extend_from_slice(SIGNING_DOMAIN);
    message.extend_from_slice(&(manifest_bytes.len() as u32).to_be_bytes());
    message.extend_from_slice(&manifest_bytes);
    message.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    message.extend_from_slice(payload);
    message
}

/// 用 32 字节种子签发（测试/CLI 用；私钥文件格式与加载在 `atlas-link::identity`）。
pub fn sign(
    seed: &[u8; 32],
    manifest: &PluginManifest,
    payload: &[u8],
    signed_at: u64,
    expires_at: u64,
) -> Result<PackageSignature, PluginError> {
    let signing_key = SigningKey::from_bytes(seed);
    let message = signing_message(manifest, payload);
    let signature = signing_key.sign(&message).to_bytes();
    Ok(PackageSignature {
        public_key: signing_key.verifying_key().to_bytes(),
        signature,
        signed_at,
        expires_at,
    })
}

/// 信任根 + 吊销列表（本地静态文件；不联网）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustStore {
    trusted_keys: Vec<[u8; PUBLIC_KEY_LEN]>,
    revoked_keys: Vec<[u8; PUBLIC_KEY_LEN]>,
}

impl TrustStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 解析文本：每行 `trusted <64位十六进制公钥>` 或 `revoked <64位十六进制公钥>`；`#` 注释与空行忽略。
    pub fn parse(text: &str) -> Result<Self, PluginError> {
        let mut store = Self::default();
        for (index, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let kind = parts.next().unwrap_or("");
            let Some(key_hex) = parts.next() else {
                return Err(PluginError::Io(format!(
                    "信任根文件第 {} 行缺少公钥：`{line}`",
                    index + 1
                )));
            };
            if parts.next().is_some() {
                return Err(PluginError::Io(format!(
                    "信任根文件第 {} 行有多余内容：`{line}`",
                    index + 1
                )));
            }
            let key = parse_public_key_hex(key_hex).map_err(|error| {
                PluginError::Io(format!("信任根文件第 {} 行：{error}", index + 1))
            })?;
            match kind {
                "trusted" => store.add_trusted(key),
                "revoked" => store.add_revoked(key),
                other => {
                    return Err(PluginError::Io(format!(
                        "信任根文件第 {} 行：未知条目 `{other}`（仅支持 `trusted` / `revoked`）",
                        index + 1
                    )));
                }
            }
        }
        Ok(store)
    }

    /// 从文件加载（缺失/不可读 → 明确错误）。
    pub fn load(path: &Path) -> Result<Self, PluginError> {
        let text = std::fs::read_to_string(path).map_err(|error| {
            PluginError::Io(format!("读取信任根文件 {} 失败：{error}", path.display()))
        })?;
        Self::parse(&text)
    }

    /// 合并另一个信任根/吊销列表（吊销优先于信任：校验时先查吊销）。
    pub fn merge(&mut self, other: TrustStore) {
        for key in other.trusted_keys {
            self.add_trusted(key);
        }
        for key in other.revoked_keys {
            self.add_revoked(key);
        }
    }

    /// 渲染为可再次解析的文本。
    pub fn to_text(&self) -> String {
        let mut out = String::from(
            "# Atlas 插件签名信任根；每行：trusted <64位hex公钥> / revoked <64位hex公钥>\n",
        );
        for key in &self.trusted_keys {
            out.push_str(&format!("trusted {}\n", public_key_hex(key)));
        }
        for key in &self.revoked_keys {
            out.push_str(&format!("revoked {}\n", public_key_hex(key)));
        }
        out
    }

    pub fn add_trusted(&mut self, key: [u8; PUBLIC_KEY_LEN]) {
        if !self.trusted_keys.contains(&key) {
            self.trusted_keys.push(key);
        }
    }

    pub fn add_revoked(&mut self, key: [u8; PUBLIC_KEY_LEN]) {
        if !self.revoked_keys.contains(&key) {
            self.revoked_keys.push(key);
        }
    }

    pub fn is_trusted(&self, key: &[u8; PUBLIC_KEY_LEN]) -> bool {
        self.trusted_keys.contains(key)
    }

    pub fn is_revoked(&self, key: &[u8; PUBLIC_KEY_LEN]) -> bool {
        self.revoked_keys.contains(key)
    }

    pub fn trusted_keys(&self) -> &[[u8; PUBLIC_KEY_LEN]] {
        &self.trusted_keys
    }

    pub fn revoked_keys(&self) -> &[[u8; PUBLIC_KEY_LEN]] {
        &self.revoked_keys
    }
}

/// 信任根/吊销列表来源类型（`TrustLoadReport::kind`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustSourceKind {
    /// 本地文件。
    File,
    /// 本次从 URL 拉取成功（并已写缓存）。
    Fetched,
    /// TTL 内命中缓存，未发起网络请求。
    Cached,
    /// 拉取失败，回退到旧缓存（带告警）。
    StaleFallback,
}

/// 信任根/吊销列表来源加载报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustLoadReport {
    pub source: String,
    pub kind: TrustSourceKind,
    pub cache_path: Option<PathBuf>,
    pub fetched_at: Option<u64>,
    pub warning: Option<String>,
}

fn is_remote_source(source: &str) -> bool {
    source.starts_with("http://") || source.starts_with("https://")
}

/// FNV-1a 64 位哈希（用于缓存文件名；非安全用途）。
fn source_hash_hex(source: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in source.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn cache_paths(cache_dir: &Path, prefix: &str, source: &str) -> (PathBuf, PathBuf) {
    let stem = format!("{prefix}-{}", source_hash_hex(source));
    (
        cache_dir.join(format!("{stem}.txt")),
        cache_dir.join(format!("{stem}.meta")),
    )
}

fn read_cache_fetched_at(meta_path: &Path) -> Option<u64> {
    std::fs::read_to_string(meta_path)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
}

fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建缓存目录 {} 失败：{error}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)
        .map_err(|error| format!("写缓存 {} 失败：{error}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .map_err(|error| format!("替换缓存 {} 失败：{error}", path.display()))
}

/// 经系统 `curl` 拉取文本（仅 http/https；超时 5s、≤256 KiB；不跟随重定向？允许 3xx 跟随：`-L`）。
fn fetch_remote_text(url: &str) -> Result<String, String> {
    let output = Command::new("curl")
        .args([
            "-sS",
            "-L",
            "--fail",
            "--max-time",
            &TRUST_FETCH_TIMEOUT_SECONDS.to_string(),
            "--max-filesize",
            &MAX_TRUST_SOURCE_BYTES.to_string(),
            url,
        ])
        .output()
        .map_err(|error| format!("执行 curl 失败（需要系统 curl）：{error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "curl 退出码 {:?}：{}",
            output.status.code(),
            stderr.trim()
        ));
    }
    if output.stdout.len() > MAX_TRUST_SOURCE_BYTES {
        return Err(format!("响应超过 {} 字节上限", MAX_TRUST_SOURCE_BYTES));
    }
    String::from_utf8(output.stdout).map_err(|_| "响应不是合法 UTF-8".to_owned())
}

/// 加载单个信任根/吊销列表来源（本地文件或 `http(s)://` URL；URL 带缓存、TTL 与失效回退）。
pub fn load_source(
    source: &str,
    cache_dir: Option<&Path>,
    cache_prefix: &str,
    ttl_seconds: u64,
    now_unix: u64,
) -> Result<(TrustStore, TrustLoadReport), PluginError> {
    let source = source.trim();
    if source.is_empty() {
        return Err(PluginError::Io("信任源不能为空".to_owned()));
    }
    if !is_remote_source(source) {
        let store = TrustStore::load(Path::new(source))?;
        return Ok((
            store,
            TrustLoadReport {
                source: source.to_owned(),
                kind: TrustSourceKind::File,
                cache_path: None,
                fetched_at: None,
                warning: None,
            },
        ));
    }
    let cache = cache_dir.map(|dir| cache_paths(dir, cache_prefix, source));
    let cached = cache.as_ref().and_then(|(data_path, meta_path)| {
        let text = std::fs::read_to_string(data_path).ok()?;
        let fetched_at = read_cache_fetched_at(meta_path);
        Some((text, fetched_at, data_path.clone()))
    });
    if let Some((text, fetched_at, data_path)) = &cached {
        let fresh = fetched_at.is_some_and(|fetched| {
            ttl_seconds > 0 && now_unix >= fetched && now_unix - fetched < ttl_seconds
        });
        if fresh {
            if let Ok(store) = TrustStore::parse(text) {
                return Ok((
                    store,
                    TrustLoadReport {
                        source: source.to_owned(),
                        kind: TrustSourceKind::Cached,
                        cache_path: Some(data_path.clone()),
                        fetched_at: *fetched_at,
                        warning: None,
                    },
                ));
            }
        }
    }
    let fetched = fetch_remote_text(source).and_then(|text| {
        TrustStore::parse(&text)
            .map(|store| (store, text))
            .map_err(|error| error.to_string())
    });
    match fetched {
        Ok((store, text)) => {
            let mut warning = None;
            let mut cache_path = None;
            if let Some((data_path, meta_path)) = &cache {
                if let Err(error) = write_atomic(data_path, &text) {
                    warning = Some(format!("信任源缓存写入失败：{error}"));
                } else if let Err(error) = write_atomic(meta_path, &format!("{now_unix}\n")) {
                    warning = Some(format!("信任源缓存时间写入失败：{error}"));
                } else {
                    cache_path = Some(data_path.clone());
                }
            }
            Ok((
                store,
                TrustLoadReport {
                    source: source.to_owned(),
                    kind: TrustSourceKind::Fetched,
                    cache_path,
                    fetched_at: Some(now_unix),
                    warning,
                },
            ))
        }
        Err(error) => {
            if let Some((text, fetched_at, data_path)) = cached {
                if let Ok(store) = TrustStore::parse(&text) {
                    let fetched_label = fetched_at
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "未知".to_owned());
                    return Ok((
                        store,
                        TrustLoadReport {
                            source: source.to_owned(),
                            kind: TrustSourceKind::StaleFallback,
                            cache_path: Some(data_path),
                            fetched_at,
                            warning: Some(format!(
                                "拉取 {} 失败（{}）；回退到缓存（拉取时间 {fetched_label}）",
                                source, error
                            )),
                        },
                    ));
                }
            }
            Err(PluginError::Io(format!(
                "加载信任源 {source} 失败：{error}"
            )))
        }
    }
}

/// 按配置加载并合并信任根与吊销列表来源（`trust_source` / `revocation_source`；均可为文件或 URL）。
pub fn load_configured(
    trust_source: Option<&str>,
    revocation_source: Option<&str>,
    cache_dir: Option<&Path>,
    ttl_seconds: u64,
    now_unix: u64,
) -> Result<(TrustStore, Vec<TrustLoadReport>), PluginError> {
    let mut store = TrustStore::new();
    let mut reports = Vec::new();
    if let Some(source) = trust_source {
        let (part, report) = load_source(source, cache_dir, "trust", ttl_seconds, now_unix)?;
        store.merge(part);
        reports.push(report);
    }
    if let Some(source) = revocation_source {
        let (part, report) = load_source(source, cache_dir, "revocation", ttl_seconds, now_unix)?;
        store.merge(part);
        reports.push(report);
    }
    Ok((store, reports))
}

/// 签名校验结论（未应用策略）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureVerdict {
    /// 包未签名（`.atlas` v1 或未签名内容）。
    Unsigned,
    /// 签名有效、公钥在信任根中、未过期、未吊销。
    Trusted {
        public_key: [u8; PUBLIC_KEY_LEN],
        signed_at: u64,
        expires_at: u64,
    },
    /// 签名有效但公钥不在信任根中。
    Untrusted {
        public_key: [u8; PUBLIC_KEY_LEN],
        signed_at: u64,
        expires_at: u64,
    },
    /// 签名与内容不匹配或公钥非法。
    Invalid(String),
    /// 签名公钥已被吊销（即使签名本身有效）。
    Revoked { public_key: [u8; PUBLIC_KEY_LEN] },
    /// 签名已过期。
    Expired {
        public_key: [u8; PUBLIC_KEY_LEN],
        expires_at: u64,
    },
    /// 签发时间晚于当前时间 + 允许偏差。
    NotYetValid {
        public_key: [u8; PUBLIC_KEY_LEN],
        signed_at: u64,
    },
}

impl SignatureVerdict {
    pub fn is_trusted(&self) -> bool {
        matches!(self, SignatureVerdict::Trusted { .. })
    }

    pub fn public_key(&self) -> Option<[u8; PUBLIC_KEY_LEN]> {
        match self {
            SignatureVerdict::Unsigned | SignatureVerdict::Invalid(_) => None,
            SignatureVerdict::Trusted { public_key, .. }
            | SignatureVerdict::Untrusted { public_key, .. }
            | SignatureVerdict::Revoked { public_key }
            | SignatureVerdict::Expired { public_key, .. }
            | SignatureVerdict::NotYetValid { public_key, .. } => Some(*public_key),
        }
    }

    /// 面向用户的中文说明（不含策略结论）。
    pub fn detail(&self) -> String {
        match self {
            SignatureVerdict::Unsigned => "未签名".to_owned(),
            SignatureVerdict::Trusted {
                public_key,
                signed_at,
                expires_at,
            } => format!(
                "签名有效且公钥受信任（公钥 {}，签发时间 {signed_at}，过期 {}）",
                short_hex(public_key),
                describe_expiry(*expires_at)
            ),
            SignatureVerdict::Untrusted {
                public_key,
                signed_at,
                expires_at,
            } => format!(
                "签名有效但公钥不受信任（公钥 {}，签发时间 {signed_at}，过期 {}）",
                short_hex(public_key),
                describe_expiry(*expires_at)
            ),
            SignatureVerdict::Invalid(reason) => format!("签名无效：{reason}"),
            SignatureVerdict::Revoked { public_key } => {
                format!("签名公钥已被吊销（公钥 {}）", short_hex(public_key))
            }
            SignatureVerdict::Expired {
                public_key,
                expires_at,
            } => format!(
                "签名已过期（公钥 {}，过期时间 {expires_at}）",
                short_hex(public_key)
            ),
            SignatureVerdict::NotYetValid {
                public_key,
                signed_at,
            } => format!(
                "签名签发时间晚于当前时间（公钥 {}，签发时间 {signed_at}）",
                short_hex(public_key)
            ),
        }
    }
}

fn describe_expiry(expires_at: u64) -> String {
    if expires_at == 0 {
        "无".to_owned()
    } else {
        expires_at.to_string()
    }
}

fn short_hex(key: &[u8; PUBLIC_KEY_LEN]) -> String {
    let full = public_key_hex(key);
    format!("{}…", &full[..16])
}

/// 校验签名并给出结论（不应用策略）。
pub fn verify(
    manifest: &PluginManifest,
    payload: &[u8],
    signature: &PackageSignature,
    now_unix: u64,
    trust: &TrustStore,
) -> SignatureVerdict {
    let Ok(verifying_key) = VerifyingKey::from_bytes(&signature.public_key) else {
        return SignatureVerdict::Invalid("公钥不是合法的 Ed25519 公钥".to_owned());
    };
    let message = signing_message(manifest, payload);
    let parsed_signature = Signature::from_bytes(&signature.signature);
    if verifying_key
        .verify_strict(&message, &parsed_signature)
        .is_err()
    {
        return SignatureVerdict::Invalid("签名与 manifest/载荷不匹配".to_owned());
    }
    if trust.is_revoked(&signature.public_key) {
        return SignatureVerdict::Revoked {
            public_key: signature.public_key,
        };
    }
    if signature.expires_at != 0 && now_unix > signature.expires_at {
        return SignatureVerdict::Expired {
            public_key: signature.public_key,
            expires_at: signature.expires_at,
        };
    }
    if signature.signed_at > now_unix.saturating_add(CLOCK_SKEW_SECONDS) {
        return SignatureVerdict::NotYetValid {
            public_key: signature.public_key,
            signed_at: signature.signed_at,
        };
    }
    if trust.is_trusted(&signature.public_key) {
        SignatureVerdict::Trusted {
            public_key: signature.public_key,
            signed_at: signature.signed_at,
            expires_at: signature.expires_at,
        }
    } else {
        SignatureVerdict::Untrusted {
            public_key: signature.public_key,
            signed_at: signature.signed_at,
            expires_at: signature.expires_at,
        }
    }
}

/// 签名校验强制级别（FR-PLG-16；默认级别文档未定义，本原型默认 `warn`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SignaturePolicy {
    /// 不校验签名。
    Off,
    /// 未受信任/无效时告警但允许加载。
    #[default]
    Warn,
    /// 要求签名有效且公钥受信任，否则拒绝加载。
    Enforce,
}

impl SignaturePolicy {
    pub fn parse(text: &str) -> Result<Self, PluginError> {
        match text.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "warn" | "warning" => Ok(Self::Warn),
            "enforce" | "strict" => Ok(Self::Enforce),
            other => Err(PluginError::Io(format!(
                "无效的签名策略 `{other}`（可选：off / warn / enforce）"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Warn => "warn",
            Self::Enforce => "enforce",
        }
    }
}

impl fmt::Display for SignaturePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SignaturePolicy {
    type Err = PluginError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// 把策略应用到校验结论：
/// - `off` 或 `Trusted` → `Ok(None)`（允许，无告警）；
/// - `warn` 且非 `Trusted` → `Ok(Some(detail))`（允许，告警）；
/// - `enforce` 且非 `Trusted` → `Err`（拒绝）。
pub fn apply_policy(
    verdict: &SignatureVerdict,
    policy: SignaturePolicy,
) -> Result<Option<String>, PluginError> {
    if verdict.is_trusted() {
        return Ok(None);
    }
    match policy {
        SignaturePolicy::Off => Ok(None),
        SignaturePolicy::Warn => Ok(Some(verdict.detail())),
        SignaturePolicy::Enforce => Err(PluginError::Io(format!(
            "签名校验未通过（策略 enforce）：{}",
            verdict.detail()
        ))),
    }
}

/// 公钥 → 64 位小写十六进制。
pub fn public_key_hex(key: &[u8; PUBLIC_KEY_LEN]) -> String {
    let mut out = String::with_capacity(64);
    for byte in key {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 64 位十六进制 → 公钥。
pub fn parse_public_key_hex(text: &str) -> Result<[u8; PUBLIC_KEY_LEN], PluginError> {
    let text = text.trim();
    if text.len() != PUBLIC_KEY_LEN * 2 {
        return Err(PluginError::Io(format!(
            "公钥十六进制长度应为 {} 位，得到 {} 位",
            PUBLIC_KEY_LEN * 2,
            text.len()
        )));
    }
    let bytes = text.as_bytes();
    let mut key = [0u8; PUBLIC_KEY_LEN];
    for (index, chunk) in bytes.chunks_exact(2).enumerate() {
        let high = hex_nibble(chunk[0]);
        let low = hex_nibble(chunk[1]);
        match (high, low) {
            (Some(high), Some(low)) => key[index] = (high << 4) | low,
            _ => {
                return Err(PluginError::Io(format!("公钥十六进制含非法字符：`{text}`")));
            }
        }
    }
    Ok(key)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
