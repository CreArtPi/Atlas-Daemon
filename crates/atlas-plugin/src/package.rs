//! `.atlas` 单文件插件包与开发形态目录（FR-PLG-13、FR-PLG-14）。
//!
//! 容器格式（版本 1，跨平台字节序固定大端）：
//!
//! ```text
//! magic      8 字节  "ATLASP01"
//! manifest   4 字节大端长度 + UTF-8 YAML（manifest.yml 内容）
//! payload    4 字节大端长度 + 入口组件字节（开发形态为 entry 指向的文件）
//! ```
//!
//! - 加载前校验 manifest 与权限声明（与开发形态同一套 [`PluginManifest`] 校验）；
//! - 入口名与载荷分离：载荷即 `entry` 指向的文件内容，`entry` 只作包内命名与开发形态文件名；
//! - 长度字段有上限（manifest 64 KiB、载荷 64 MiB，占位值待定稿），截断/多余字节/魔数不符均拒绝；
//! - 开发形态目录：`manifest.yml` + `manifest.entry` 指向的文件，两者走同一校验；
//! - **签名（FR-PLG-16，`.atlas` v2）**：已签名包使用魔数 `ATLASP02`，在载荷后追加 114 字节签名块
//!   （见 [`crate::signature`]）；未签名包仍为 `ATLASP01`；校验策略（off/warn/enforce）与信任根/吊销
//!   列表见 `signature` 模块。`.atlas` 打包/签名/校验 CLI 子命令见 `atlas-cli plugin pack|sign|validate`。

use std::path::Path;

use crate::manifest::{PluginError, PluginManifest, MANIFEST_FILE_NAME};
use crate::signature::{self, PackageSignature, SignatureVerdict, TrustStore};

/// `.atlas` 包魔数（未签名，格式版本 01）。
pub const PACKAGE_MAGIC: [u8; 8] = *b"ATLASP01";
/// `.atlas` 包魔数（已签名，格式版本 02：载荷后追加签名块）。
pub const SIGNED_PACKAGE_MAGIC: [u8; 8] = *b"ATLASP02";
/// 签名块版本。
pub const SIGNATURE_BLOCK_VERSION: u8 = 1;
/// 签名算法编号：Ed25519。
pub const SIGNATURE_ALG_ED25519: u8 = 1;
/// 签名块字节数（1 + 1 + 32 + 64 + 8 + 8）。
pub const SIGNATURE_BLOCK_LEN: usize = 114;
/// manifest 文本长度上限（64 KiB 占位值）。
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
/// 组件载荷长度上限（64 MiB 占位值）。
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

/// 一个已校验的插件包：manifest + 入口组件载荷 + 可选签名块。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtlasPackage {
    pub manifest: PluginManifest,
    pub payload: Vec<u8>,
    pub signature: Option<PackageSignature>,
}

fn read_u32(bytes: &[u8], offset: &mut usize, what: &str) -> Result<u32, PluginError> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| PluginError::Package(format!("{what} 越界")))?;
    if end > bytes.len() {
        return Err(PluginError::Package(format!(
            "包被截断：缺少{what}（需要 4 字节）"
        )));
    }
    let mut raw = [0u8; 4];
    raw.copy_from_slice(&bytes[*offset..end]);
    *offset = end;
    Ok(u32::from_be_bytes(raw))
}

fn read_bytes<'a>(
    bytes: &'a [u8],
    offset: &mut usize,
    len: usize,
    what: &str,
) -> Result<&'a [u8], PluginError> {
    let end = offset
        .checked_add(len)
        .ok_or_else(|| PluginError::Package(format!("{what} 越界")))?;
    if end > bytes.len() {
        return Err(PluginError::Package(format!(
            "包被截断：{what} 需要 {len} 字节，剩余 {} 字节",
            bytes.len() - *offset
        )));
    }
    let slice = &bytes[*offset..end];
    *offset = end;
    Ok(slice)
}

impl AtlasPackage {
    /// 构造并校验（manifest 结构校验、载荷非空与上限）。
    pub fn new(manifest: PluginManifest, payload: Vec<u8>) -> Result<Self, PluginError> {
        manifest.validate()?;
        if payload.is_empty() {
            return Err(PluginError::Package("插件组件载荷为空".to_owned()));
        }
        if payload.len() > MAX_PAYLOAD_BYTES {
            return Err(PluginError::Package(format!(
                "插件组件载荷过长（{} 字节，上限 {MAX_PAYLOAD_BYTES}）",
                payload.len()
            )));
        }
        Ok(Self {
            manifest,
            payload,
            signature: None,
        })
    }

    /// 用 32 字节种子为本包签名（返回带签名的新包；`expires_at == 0` 表示永不过期）。
    ///
    /// 私钥文件格式与加载见 `atlas-link::identity`（CLI `plugin sign` 使用 `.atlas/keys/...` 密钥文件）。
    pub fn sign(
        &self,
        seed: &[u8; 32],
        signed_at: u64,
        expires_at: u64,
    ) -> Result<Self, PluginError> {
        let signature =
            signature::sign(seed, &self.manifest, &self.payload, signed_at, expires_at)?;
        Ok(Self {
            manifest: self.manifest.clone(),
            payload: self.payload.clone(),
            signature: Some(signature),
        })
    }

    /// 校验签名（不应用策略）；未签名返回 [`SignatureVerdict::Unsigned`]。
    pub fn verify(&self, now_unix: u64, trust: &TrustStore) -> SignatureVerdict {
        match &self.signature {
            None => SignatureVerdict::Unsigned,
            Some(signature) => {
                signature::verify(&self.manifest, &self.payload, signature, now_unix, trust)
            }
        }
    }

    /// 编码为 `.atlas` 容器字节。
    pub fn encode(&self) -> Result<Vec<u8>, PluginError> {
        self.manifest.validate()?;
        if self.payload.is_empty() {
            return Err(PluginError::Package("插件组件载荷为空".to_owned()));
        }
        if self.payload.len() > MAX_PAYLOAD_BYTES {
            return Err(PluginError::Package(format!(
                "插件组件载荷过长（{} 字节，上限 {MAX_PAYLOAD_BYTES}）",
                self.payload.len()
            )));
        }
        let manifest_bytes = self.manifest.to_yaml().into_bytes();
        if manifest_bytes.len() > MAX_MANIFEST_BYTES {
            return Err(PluginError::Package(format!(
                "manifest 过长（{} 字节，上限 {MAX_MANIFEST_BYTES}）",
                manifest_bytes.len()
            )));
        }
        let mut out = Vec::with_capacity(
            8 + 4 + manifest_bytes.len() + 4 + self.payload.len() + SIGNATURE_BLOCK_LEN,
        );
        let magic = if self.signature.is_some() {
            SIGNED_PACKAGE_MAGIC
        } else {
            PACKAGE_MAGIC
        };
        out.extend_from_slice(&magic);
        out.extend_from_slice(&(manifest_bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(&manifest_bytes);
        out.extend_from_slice(&(self.payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&self.payload);
        if let Some(signature) = &self.signature {
            out.extend_from_slice(&signature.encode());
        }
        Ok(out)
    }

    /// 从容器字节解码并校验；拒绝魔数不符、截断、超限、非法 manifest 与尾随字节。
    pub fn decode(bytes: &[u8]) -> Result<Self, PluginError> {
        if bytes.len() < PACKAGE_MAGIC.len() {
            return Err(PluginError::Package(
                "数据过短，缺少 .atlas 包头（magic）".to_owned(),
            ));
        }
        let magic = &bytes[..PACKAGE_MAGIC.len()];
        let signed = if magic == SIGNED_PACKAGE_MAGIC {
            true
        } else if magic == PACKAGE_MAGIC {
            false
        } else {
            return Err(PluginError::Package(format!(
                "不是有效的 .atlas 包（期望 magic `ATLASP01` 或 `ATLASP02`，得到 `{}`）",
                String::from_utf8_lossy(magic)
            )));
        };
        let mut offset = PACKAGE_MAGIC.len();
        let manifest_len = read_u32(bytes, &mut offset, "manifest 长度")? as usize;
        if manifest_len == 0 {
            return Err(PluginError::Package("manifest 为空".to_owned()));
        }
        if manifest_len > MAX_MANIFEST_BYTES {
            return Err(PluginError::Package(format!(
                "manifest 过长（{manifest_len} 字节，上限 {MAX_MANIFEST_BYTES}）"
            )));
        }
        let manifest_bytes = read_bytes(bytes, &mut offset, manifest_len, "manifest")?;
        let manifest_text = std::str::from_utf8(manifest_bytes)
            .map_err(|_| PluginError::Package("manifest 不是有效 UTF-8".to_owned()))?;
        let manifest = PluginManifest::from_yaml(manifest_text).map_err(|error| match error {
            PluginError::Manifest(what) => {
                PluginError::Package(format!("manifest 校验失败：{what}"))
            }
            other => other,
        })?;
        let payload_len = read_u32(bytes, &mut offset, "载荷长度")? as usize;
        if payload_len == 0 {
            return Err(PluginError::Package("插件组件载荷为空".to_owned()));
        }
        if payload_len > MAX_PAYLOAD_BYTES {
            return Err(PluginError::Package(format!(
                "插件组件载荷过长（{payload_len} 字节，上限 {MAX_PAYLOAD_BYTES}）"
            )));
        }
        let payload = read_bytes(bytes, &mut offset, payload_len, "组件载荷")?.to_vec();
        let signature = if signed {
            let block = read_bytes(
                bytes,
                &mut offset,
                SIGNATURE_BLOCK_LEN,
                "签名块（114 字节）",
            )?;
            Some(PackageSignature::decode(block)?)
        } else {
            None
        };
        if offset != bytes.len() {
            return Err(PluginError::Package(format!(
                "包末尾存在多余字节（{} 字节）",
                bytes.len() - offset
            )));
        }
        Ok(Self {
            manifest,
            payload,
            signature,
        })
    }

    /// 加载：文件按 `.atlas` 容器解析；目录按开发形态（`manifest.yml` + 入口文件）。
    pub fn load(path: &Path) -> Result<Self, PluginError> {
        if path.is_dir() {
            let manifest_path = path.join(MANIFEST_FILE_NAME);
            let text = std::fs::read_to_string(&manifest_path).map_err(|error| {
                PluginError::Io(format!("读取 {} 失败：{error}", manifest_path.display()))
            })?;
            let manifest = PluginManifest::from_yaml(&text)?;
            let entry_path = path.join(&manifest.entry);
            let payload = std::fs::read(&entry_path).map_err(|error| {
                PluginError::Io(format!(
                    "读取入口文件 {} 失败：{error}",
                    entry_path.display()
                ))
            })?;
            Self::new(manifest, payload)
        } else {
            let bytes = std::fs::read(path).map_err(|error| {
                PluginError::Io(format!("读取 {} 失败：{error}", path.display()))
            })?;
            Self::decode(&bytes)
        }
    }

    /// 写出 `.atlas` 单文件（必要时创建父目录）。
    pub fn save(&self, path: &Path) -> Result<(), PluginError> {
        let bytes = self.encode()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    PluginError::Io(format!("创建目录 {} 失败：{error}", parent.display()))
                })?;
            }
        }
        std::fs::write(path, bytes)
            .map_err(|error| PluginError::Io(format!("写入 {} 失败：{error}", path.display())))?;
        Ok(())
    }

    /// 把开发形态目录打包为 `.atlas` 单文件（FR-PLG-13/14）。
    pub fn pack_directory(dir: &Path, output: &Path) -> Result<Self, PluginError> {
        let package = Self::load(dir)?;
        package.save(output)?;
        Ok(package)
    }
}
