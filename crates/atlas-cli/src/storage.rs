//! FR-CAP-03：磁盘配额与清理（插件数据目录、`.atlas/cache/` 缓存、仓库元数据缓存预留目录）。
//!
//! - 插件数据目录：`<node>/data/<plugin_id>/`（KV `store.json` + 沙箱文件 `files/`）。
//!   `plugin_data_quota_mb`（默认 16；0=禁用）为**单插件**数据目录配额，由 WASM 宿主在
//!   `store_set_json` / `file_write` 前检查，超限返回 `-5`（宿主写配额语义）；
//!   不自动删除数据，孤目录（插件已不存在）仅在显式 `storage prune --data-orphans` 时清理。
//! - 缓存目录：`<node>/.atlas/cache/`（签名信任根/吊销列表缓存；`repo/` 预留仓库元数据缓存）。
//!   `cache_quota_mb`（默认 32；0=禁用）与 `cache_max_age_seconds`（默认 7 天；0=不按时间）
//!   由 `prune_cache` 按「先按年龄、再按 mtime 最旧优先」清理；启动时（`cache_cleanup_on_start`，
//!   默认 true）与 `storage prune` 触发。
//! - 仓库元数据缓存（`.atlas/cache/repo/`）当前未实现仓库功能，目录已纳入缓存配额与清理范围。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use atlas_core::config::{Config, ConfigValue};
use atlas_plugin::manifest::PluginManifest;

/// 目录占用（递归）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub files: u64,
    pub bytes: u64,
}

/// 递归统计目录文件数/字节（忽略 IO 错误）。
pub fn dir_usage(dir: &Path) -> Usage {
    let mut usage = Usage::default();
    collect_files(dir, &mut |_path, len, _mtime| {
        usage.files += 1;
        usage.bytes += len;
    });
    usage
}

/// 收集目录下所有普通文件（递归；忽略 IO 错误）。
fn collect_files(dir: &Path, visit: &mut impl FnMut(&Path, u64, Option<u64>)) {
    fn walk(dir: &Path, visit: &mut impl FnMut(&Path, u64, Option<u64>)) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                walk(&path, visit);
            } else if metadata.is_file() {
                let mtime = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|duration| duration.as_secs());
                visit(&path, metadata.len(), mtime);
            }
        }
    }
    walk(dir, visit);
}

/// 缓存清理结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CachePruneReport {
    pub removed_files: usize,
    pub removed_bytes: u64,
    pub kept_files: usize,
    pub kept_bytes: u64,
    pub quota_bytes: Option<u64>,
    pub max_age_seconds: u64,
}

/// 清理缓存目录：
/// 1) 删除 mtime 早于 `now - max_age_seconds` 的文件（`max_age_seconds=0` 禁用）；
/// 2) 若仍超过 `quota_bytes`，按 mtime 从旧到新删除直到不超限。
/// 目录不存在返回空报告；删除失败的文件保留并计入 kept。
pub fn prune_cache(
    cache_dir: &Path,
    quota_bytes: Option<u64>,
    max_age_seconds: u64,
    now_unix: u64,
) -> CachePruneReport {
    let mut files: Vec<(PathBuf, u64, Option<u64>)> = Vec::new();
    collect_files(cache_dir, &mut |path, len, mtime| {
        files.push((path.to_path_buf(), len, mtime));
    });
    let mut report = CachePruneReport {
        kept_files: files.len(),
        kept_bytes: files.iter().map(|(_, len, _)| *len).sum(),
        quota_bytes,
        max_age_seconds,
        ..CachePruneReport::default()
    };
    let mut remaining: Vec<(PathBuf, u64, Option<u64>)> = Vec::new();
    let remove = |path: &Path, len: u64, report: &mut CachePruneReport| -> bool {
        match std::fs::remove_file(path) {
            Ok(()) => {
                report.removed_files += 1;
                report.removed_bytes += len;
                true
            }
            Err(_) => false,
        }
    };
    for (path, len, mtime) in files {
        let too_old = max_age_seconds > 0
            && mtime.is_some_and(|mtime| mtime.saturating_add(max_age_seconds) < now_unix);
        if too_old && remove(&path, len, &mut report) {
            continue;
        }
        remaining.push((path, len, mtime));
    }
    if let Some(quota) = quota_bytes {
        let mut total: u64 = remaining.iter().map(|(_, len, _)| *len).sum();
        if total > quota {
            remaining.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
            let mut kept: Vec<(PathBuf, u64, Option<u64>)> = Vec::new();
            for (path, len, mtime) in remaining {
                if total > quota && remove(&path, len, &mut report) {
                    total = total.saturating_sub(len);
                    continue;
                }
                kept.push((path, len, mtime));
            }
            remaining = kept;
        }
    }
    report.kept_files = remaining.len();
    report.kept_bytes = remaining.iter().map(|(_, len, _)| *len).sum();
    report
}

/// 已安装插件 ID（扫描 `<node>/plugins`；开发目录与 `.disabled`；忽略解析失败项）。
pub fn installed_plugin_ids(plugins_root: &Path) -> Vec<String> {
    let mut ids = Vec::new();
    let Ok(entries) = std::fs::read_dir(plugins_root) else {
        return ids;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let manifest_path = path.join(atlas_plugin::manifest::MANIFEST_FILE_NAME);
        if let Ok(text) = std::fs::read_to_string(&manifest_path) {
            if let Ok(manifest) = PluginManifest::from_yaml(&text) {
                if !ids.contains(&manifest.id) {
                    ids.push(manifest.id);
                }
            }
        }
    }
    ids.sort();
    ids
}

/// 列出插件数据目录（`<node>/data/*`）及占用。
pub fn data_dirs(data_root: &Path) -> Vec<(String, Usage)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(data_root) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            out.push((name, dir_usage(&path)));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// 删除孤立的插件数据目录（`data/<id>` 不在已安装插件集合中）；返回被删除的 `(id, bytes)`。
pub fn prune_orphan_data(data_root: &Path, installed: &[String]) -> Vec<(String, u64)> {
    let mut removed = Vec::new();
    let Ok(entries) = std::fs::read_dir(data_root) else {
        return removed;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if installed.iter().any(|id| id == &name) {
            continue;
        }
        let bytes = dir_usage(&path).bytes;
        if std::fs::remove_dir_all(&path).is_ok() {
            removed.push((name, bytes));
        }
    }
    removed.sort_by(|a, b| a.0.cmp(&b.0));
    removed
}

/// 读取 `*_quota_mb` 配置（默认 `default_mb`；0 → 禁用/None；支持整数或字符串）。
pub fn config_quota_mb(config: &Config, key: &str, default_mb: u64) -> Result<Option<u64>, String> {
    let mb = match config.get(key) {
        None => default_mb,
        Some(ConfigValue::Int(value)) if *value >= 0 => *value as u64,
        Some(ConfigValue::Str(text)) => text
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("配置项 `{key}` 必须是非负整数（单位 MiB）"))?,
        Some(_) => return Err(format!("配置项 `{key}` 必须是非负整数（单位 MiB）")),
    };
    Ok(if mb == 0 {
        None
    } else {
        Some(mb.saturating_mul(1024 * 1024))
    })
}

/// 读取非负整数配置（支持整数或字符串）。
pub fn config_u64(config: &Config, key: &str, default: u64) -> Result<u64, String> {
    match config.get(key) {
        None => Ok(default),
        Some(ConfigValue::Int(value)) if *value >= 0 => Ok(*value as u64),
        Some(ConfigValue::Str(text)) => text
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("配置项 `{key}` 必须是非负整数")),
        Some(_) => Err(format!("配置项 `{key}` 必须是非负整数")),
    }
}

/// 读取布尔配置（支持 bool 或 `true`/`false` 字符串）。
pub fn config_bool(config: &Config, key: &str, default: bool) -> Result<bool, String> {
    match config.get(key) {
        None => Ok(default),
        Some(ConfigValue::Bool(value)) => Ok(*value),
        Some(ConfigValue::Str(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(true),
            "false" | "0" | "no" | "off" => Ok(false),
            _ => Err(format!("配置项 `{key}` 必须是 true/false")),
        },
        Some(_) => Err(format!("配置项 `{key}` 必须是 true/false")),
    }
}

/// 当前 Unix 秒（供 CLI 清理默认时间）。
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("atlas-storage-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn prune_cache_by_quota_and_age() {
        let root = temp_root("prune-cache");
        let cache = root.join("cache");
        std::fs::create_dir_all(cache.join("repo")).unwrap();
        // 写 3 个 400 KiB 文件：总 1.2 MiB；配额 1 MiB → 至少删 1 个，剩余 ≤ 1 MiB。
        for name in ["a.bin", "b.bin", "c.bin"] {
            std::fs::write(cache.join(name), vec![0u8; 400 * 1024]).unwrap();
        }
        std::fs::write(cache.join("repo").join("meta.bin"), vec![0u8; 100 * 1024]).unwrap();
        let report = prune_cache(&cache, Some(1024 * 1024), 0, 1_000_000);
        assert_eq!(report.quota_bytes, Some(1024 * 1024));
        assert!(report.removed_files >= 1, "{report:?}");
        assert!(report.kept_bytes <= 1024 * 1024, "{report:?}");
        // 年龄清理：now 取当前时间 + 1 天，确保所有文件都超过 60 秒年龄 → 全部清理。
        let age_report = prune_cache(&cache, None, 60, unix_now() + 86_400);
        assert!(age_report.removed_files >= 1, "{age_report:?}");
        assert_eq!(age_report.kept_files, 0, "{age_report:?}");
        // 0 年龄 + 0 配额 = 不清理。
        let keep_report = prune_cache(&root.join("missing"), None, 0, 0);
        assert_eq!(keep_report.removed_files, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_orphan_data_keeps_installed_and_config_parses() {
        let root = temp_root("orphans");
        let data = root.join("data");
        std::fs::create_dir_all(data.join("keep")).unwrap();
        std::fs::create_dir_all(data.join("orphan")).unwrap();
        std::fs::write(data.join("keep").join("store.json"), b"{}").unwrap();
        std::fs::write(data.join("orphan").join("big.bin"), vec![0u8; 2048]).unwrap();
        assert_eq!(data_dirs(&data).len(), 2);
        let removed = prune_orphan_data(&data, &["keep".to_owned()]);
        assert_eq!(removed, vec![("orphan".to_owned(), 2048)]);
        assert!(data.join("keep").exists());
        assert!(!data.join("orphan").exists());
        let config = Config::parse(
            "plugin_data_quota_mb: 0\ncache_quota_mb: 2\ncache_max_age_seconds: 60\ncache_cleanup_on_start: false\n",
        )
        .unwrap();
        assert_eq!(
            config_quota_mb(&config, "plugin_data_quota_mb", 16).unwrap(),
            None
        );
        assert_eq!(
            config_quota_mb(&config, "cache_quota_mb", 32).unwrap(),
            Some(2 * 1024 * 1024)
        );
        assert_eq!(
            config_u64(&config, "cache_max_age_seconds", 7 * 86400).unwrap(),
            60
        );
        assert!(!config_bool(&config, "cache_cleanup_on_start", true).unwrap());
        assert_eq!(
            config_quota_mb(&config, "missing", 16).unwrap(),
            Some(16 * 1024 * 1024)
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
