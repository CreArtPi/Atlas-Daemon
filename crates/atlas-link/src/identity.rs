//! 节点身份：Ed25519 签名/验签与私钥文件（FR-XS-24 的签名落地）。
//!
//! - [`Ed25519Identity`] 实现 [`Identity`]：48 字节公钥外的 32 字节 Ed25519 公钥、64 字节签名；
//! - [`Ed25519Verifier`] 实现 [`SignatureVerifier`]：严格验签（`verify_strict`）；
//! - 私钥文件：`.atlas/keys/node.key`，文本格式（注释行 + `atlas-node-key-v1` + 64 位十六进制
//!   种子），`load_or_create_private_key` 在缺失时用操作系统随机源生成；
//! - 私钥只在节点侧，公钥随 Register 上报；**静态加密、备份/恢复与轮换流程仍待 FR-XS-24 定稿**
//!   （当前文件仅以 Unix 0600 权限保护，Windows 仅依赖目录 ACL；不进入版本库）。
//!
//! 密钥文件示例：
//! ```text
//! # Atlas 节点私钥（Ed25519 32 字节种子）；请勿分享或提交到版本库。
//! atlas-node-key-v1
//! 9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60
//! ```

use std::fmt;
use std::fs;
use std::path::Path;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

use crate::handshake::{Identity, SignatureVerifier};

/// 私钥文件头（版本标识）。
pub const KEY_FILE_HEADER: &str = "atlas-node-key-v1";
/// Ed25519 公钥字节数。
pub const PUBLIC_KEY_LEN: usize = 32;
/// Ed25519 签名字节数。
pub const SIGNATURE_LEN: usize = 64;

#[derive(Debug)]
pub enum KeyError {
    Io(std::io::Error),
    InvalidFormat(String),
    Random(String),
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyError::Io(e) => write!(f, "node key io error: {e}"),
            KeyError::InvalidFormat(what) => write!(f, "invalid node key file: {what}"),
            KeyError::Random(what) => write!(f, "node key randomness error: {what}"),
        }
    }
}

impl std::error::Error for KeyError {}

impl From<std::io::Error> for KeyError {
    fn from(value: std::io::Error) -> Self {
        KeyError::Io(value)
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0F) as usize] as char);
    }
    out
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || bytes.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

/// Ed25519 节点身份（持有私钥）。
pub struct Ed25519Identity {
    signing: SigningKey,
}

impl Ed25519Identity {
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self {
            signing: SigningKey::from_bytes(seed),
        }
    }

    /// 用操作系统随机源生成新身份。
    pub fn generate() -> Result<Self, KeyError> {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).map_err(|e| KeyError::Random(e.to_string()))?;
        Ok(Self::from_seed(&seed))
    }

    /// 导出 32 字节私钥种子（仅用于保存私钥文件；不得发送给模块）。
    pub fn seed(&self) -> [u8; 32] {
        self.signing.to_bytes()
    }

    pub fn public_key_bytes(&self) -> [u8; PUBLIC_KEY_LEN] {
        self.signing.verifying_key().to_bytes()
    }

    pub fn public_key_hex(&self) -> String {
        hex_encode(&self.public_key_bytes())
    }

    pub fn sign_bytes(&self, message: &[u8]) -> [u8; SIGNATURE_LEN] {
        self.signing.sign(message).to_bytes()
    }
}

impl fmt::Debug for Ed25519Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ed25519Identity")
            .field("public_key", &self.public_key_hex())
            .finish()
    }
}

impl Identity for Ed25519Identity {
    fn public_key(&self) -> Vec<u8> {
        self.public_key_bytes().to_vec()
    }

    fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.sign_bytes(message).to_vec()
    }
}

/// Ed25519 验签器（模块侧或测试用）。
#[derive(Debug, Clone, Copy, Default)]
pub struct Ed25519Verifier;

impl SignatureVerifier for Ed25519Verifier {
    fn verify(&self, public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
        let Ok(public_key) = <[u8; PUBLIC_KEY_LEN]>::try_from(public_key) else {
            return false;
        };
        let Ok(signature) = <[u8; SIGNATURE_LEN]>::try_from(signature) else {
            return false;
        };
        let Ok(verifying_key) = VerifyingKey::from_bytes(&public_key) else {
            return false;
        };
        let signature = Signature::from_bytes(&signature);
        verifying_key.verify_strict(message, &signature).is_ok()
    }
}

/// 编码私钥文件文本（含注释、版本头与十六进制种子）。
pub fn encode_key_file(seed: &[u8; 32]) -> String {
    format!(
        "# Atlas 节点私钥（Ed25519 32 字节种子）；请勿分享或提交到版本库。\n{KEY_FILE_HEADER}\n{}\n",
        hex_encode(seed)
    )
}

/// 解析私钥文件文本：跳过空行与 `#` 注释；要求版本头 + 64 位十六进制种子，不允许多余内容。
pub fn decode_key_file(text: &str) -> Result<[u8; 32], KeyError> {
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    let Some(header) = lines.next() else {
        return Err(KeyError::InvalidFormat("missing header".to_owned()));
    };
    if header != KEY_FILE_HEADER {
        return Err(KeyError::InvalidFormat(format!(
            "expected header `{KEY_FILE_HEADER}`, got `{header}`"
        )));
    }
    let Some(seed_hex) = lines.next() else {
        return Err(KeyError::InvalidFormat("missing seed".to_owned()));
    };
    let seed = hex_decode(seed_hex)
        .ok_or_else(|| KeyError::InvalidFormat("seed is not valid hex".to_owned()))?;
    let seed: [u8; 32] = seed.try_into().map_err(|_| {
        KeyError::InvalidFormat(format!(
            "seed must be {PUBLIC_KEY_LEN} bytes, got {}",
            seed_hex.len() / 2
        ))
    })?;
    if let Some(extra) = lines.next() {
        return Err(KeyError::InvalidFormat(format!(
            "unexpected trailing content `{extra}`"
        )));
    }
    Ok(seed)
}

/// 从文件加载私钥。
pub fn load_private_key(path: &Path) -> Result<Ed25519Identity, KeyError> {
    let text = fs::read_to_string(path)?;
    let seed = decode_key_file(&text)?;
    Ok(Ed25519Identity::from_seed(&seed))
}

/// 保存私钥（先写临时文件再替换；Unix 上设为 0600）。
pub fn save_private_key(path: &Path, identity: &Ed25519Identity) -> Result<(), KeyError> {
    let text = encode_key_file(&identity.seed());
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = path.with_extension("key.tmp");
    fs::write(&tmp, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// 加载私钥；文件不存在时生成并保存。返回 `(identity, created)`。
pub fn load_or_create_private_key(path: &Path) -> Result<(Ed25519Identity, bool), KeyError> {
    if path.exists() {
        Ok((load_private_key(path)?, false))
    } else {
        let identity = Ed25519Identity::generate()?;
        save_private_key(path, &identity)?;
        Ok((identity, true))
    }
}
