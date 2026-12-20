//! FR-CAP-04：节点自监控（内存 / 句柄 / 磁盘 / 队列深度）。
//!
//! - 采样：`memory_rss_bytes`（进程 RSS）、`handle_count`（进程句柄/文件描述符数）、
//!   `disk_used_bytes`（节点自有目录 `logs/` + `data/` + `.atlas/` 占用）、
//!   `log_report_queue_depth`、`link_outbox_depth`。字段集与 `node.resources@v1`（P2 指标快照）
//!   及 FR-MGR-02 资源占用字段一致（不另立第二套字段名）。
//! - 阈值（`config.yml` 的 `self_monitor.*`，单位 MB/个；0 = 关闭该项检查）：
//!   `memory_mb`（默认 512）、`handles`（默认 4096）、`disk_mb`（默认 2048）、`queue_depth`（默认 800）；
//!   `enabled`（默认 true）、`interval_seconds`（默认 10，最小 1）。
//! - 超阈值：写节点运行日志（`[self-monitor] 资源超阈值：...`）、控制台输出，并在 `--link` 时上报
//!   `node.resources@v1`（P2 通知，可丢弃；字段沿用上述资源占用字段，不新增数据项/能力）。
//! - 采样失败/平台不支持（如持句柄数不可用）：对应字段为 `None` 并跳过该阈值检查，不影响其他项。

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use atlas_core::config::Config;

use crate::link::ResourceReport;
use crate::storage::{config_bool, config_u64};

/// 自监控配置（默认值见模块文档）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfMonitorOptions {
    pub enabled: bool,
    pub interval_seconds: u64,
    pub memory_mb: u64,
    pub handles: u64,
    pub disk_mb: u64,
    pub queue_depth: u64,
}

impl Default for SelfMonitorOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_seconds: 10,
            memory_mb: 512,
            handles: 4096,
            disk_mb: 2048,
            queue_depth: 800,
        }
    }
}

impl SelfMonitorOptions {
    /// 从 `config.yml` 读取 `self_monitor.*`；缺失用默认值，非法值回退默认值。
    pub fn from_config(config: &Config) -> Self {
        let defaults = Self::default();
        Self {
            enabled: config_bool(config, "self_monitor.enabled", defaults.enabled)
                .unwrap_or(defaults.enabled),
            interval_seconds: config_u64(
                config,
                "self_monitor.interval_seconds",
                defaults.interval_seconds,
            )
            .unwrap_or(defaults.interval_seconds)
            .clamp(1, 3600),
            memory_mb: config_u64(config, "self_monitor.memory_mb", defaults.memory_mb)
                .unwrap_or(defaults.memory_mb),
            handles: config_u64(config, "self_monitor.handles", defaults.handles)
                .unwrap_or(defaults.handles),
            disk_mb: config_u64(config, "self_monitor.disk_mb", defaults.disk_mb)
                .unwrap_or(defaults.disk_mb),
            queue_depth: config_u64(config, "self_monitor.queue_depth", defaults.queue_depth)
                .unwrap_or(defaults.queue_depth),
        }
    }
}

/// 一次资源采样（字段沿用 FR-MGR-02 资源占用字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceSample {
    pub sampled_at: u64,
    pub memory_rss_bytes: Option<u64>,
    pub handle_count: Option<u64>,
    pub disk_used_bytes: Option<u64>,
    pub log_report_queue_depth: u64,
    pub link_outbox_depth: u64,
}

/// 超阈值判定结果（`exceeded` 使用资源字段名，便于日志与上报对齐）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceAlert {
    pub exceeded: Vec<&'static str>,
    pub message: String,
}

impl ResourceSample {
    /// 转为链路上报 `ResourceReport`（`node.resources@v1`，P2）。
    pub fn to_report(&self, alert: &ResourceAlert) -> ResourceReport {
        ResourceReport {
            sampled_at: self.sampled_at,
            memory_rss_bytes: self.memory_rss_bytes,
            handle_count: self.handle_count,
            disk_used_bytes: self.disk_used_bytes,
            log_report_queue_depth: self.log_report_queue_depth,
            link_outbox_depth: self.link_outbox_depth,
            exceeded: alert
                .exceeded
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            summary: format!("节点资源超阈值：{}", alert.message),
        }
    }
}

fn mib_to_bytes(mb: u64) -> u64 {
    mb.saturating_mul(1024 * 1024)
}

/// 判定采样是否超过阈值；未超阈值返回 `None`。阈值为 0 表示关闭该项检查。
pub fn evaluate(options: &SelfMonitorOptions, sample: &ResourceSample) -> Option<ResourceAlert> {
    let mut exceeded: Vec<&'static str> = Vec::new();
    let mut details: Vec<String> = Vec::new();
    if options.memory_mb > 0 {
        if let Some(actual) = sample.memory_rss_bytes {
            let threshold = mib_to_bytes(options.memory_mb);
            if actual > threshold {
                exceeded.push("memory_rss_bytes");
                details.push(format!(
                    "memory_rss_bytes={actual}（阈值 {threshold} 字节）"
                ));
            }
        }
    }
    if options.handles > 0 {
        if let Some(actual) = sample.handle_count {
            if actual > options.handles {
                exceeded.push("handle_count");
                details.push(format!("handle_count={actual}（阈值 {}）", options.handles));
            }
        }
    }
    if options.disk_mb > 0 {
        if let Some(actual) = sample.disk_used_bytes {
            let threshold = mib_to_bytes(options.disk_mb);
            if actual > threshold {
                exceeded.push("disk_used_bytes");
                details.push(format!("disk_used_bytes={actual}（阈值 {threshold} 字节）"));
            }
        }
    }
    if options.queue_depth > 0 {
        if sample.log_report_queue_depth > options.queue_depth {
            exceeded.push("log_report_queue_depth");
            details.push(format!(
                "log_report_queue_depth={}（阈值 {}）",
                sample.log_report_queue_depth, options.queue_depth
            ));
        }
        if sample.link_outbox_depth > options.queue_depth {
            exceeded.push("link_outbox_depth");
            details.push(format!(
                "link_outbox_depth={}（阈值 {}）",
                sample.link_outbox_depth, options.queue_depth
            ));
        }
    }
    if exceeded.is_empty() {
        return None;
    }
    Some(ResourceAlert {
        exceeded,
        message: format!("资源超阈值：{}", details.join("；")),
    })
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// 进程 RSS（字节；经 `sysinfo`；失败返回 `None`）。
fn memory_rss_bytes() -> Option<u64> {
    let pid = sysinfo::Pid::from_u32(std::process::id());
    let mut system = sysinfo::System::new();
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]));
    system.process(pid).map(|process| process.memory())
}

#[cfg(windows)]
fn handle_count() -> Option<u64> {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut count: u32 = 0;
    // SAFETY: `GetCurrentProcess` 返回当前进程伪句柄，`count` 为有效可写局部变量。
    let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
    if ok != 0 {
        Some(u64::from(count))
    } else {
        None
    }
}

#[cfg(unix)]
fn handle_count() -> Option<u64> {
    // Linux：/proc/self/fd；部分 Unix：/dev/fd（含目录自身一项，足够用于阈值监控）。
    let dir = std::fs::read_dir("/proc/self/fd")
        .or_else(|_| std::fs::read_dir("/dev/fd"))
        .ok()?;
    Some(dir.count() as u64)
}

#[cfg(not(any(windows, unix)))]
fn handle_count() -> Option<u64> {
    None
}

fn dir_size_bytes(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file() {
                if let Ok(metadata) = entry.metadata() {
                    total = total.saturating_add(metadata.len());
                }
            }
        }
    }
    total
}

/// 节点自有目录（`logs/` + `data/` + `.atlas/`）占用字节数；用于 `disk_used_bytes`。
pub fn disk_used_bytes(workdir: &Path) -> u64 {
    ["logs", "data", ".atlas"]
        .iter()
        .map(|name| dir_size_bytes(&workdir.join(name)))
        .fold(0u64, u64::saturating_add)
}

/// 执行一次完整采样（OS 指标 + 传入的队列深度）。
pub fn collect(
    workdir: &Path,
    log_report_queue_depth: u64,
    link_outbox_depth: u64,
) -> ResourceSample {
    ResourceSample {
        sampled_at: now_unix(),
        memory_rss_bytes: memory_rss_bytes(),
        handle_count: handle_count(),
        disk_used_bytes: Some(disk_used_bytes(workdir)),
        log_report_queue_depth,
        link_outbox_depth,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("atlas-selfmon-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn options_defaults_and_config_overrides() {
        let defaults =
            SelfMonitorOptions::from_config(&Config::parse("handler: vanilla\n").unwrap());
        assert_eq!(defaults, SelfMonitorOptions::default());
        assert!(defaults.enabled);
        assert_eq!(defaults.interval_seconds, 10);
        assert_eq!(defaults.memory_mb, 512);
        assert_eq!(defaults.handles, 4096);
        assert_eq!(defaults.disk_mb, 2048);
        assert_eq!(defaults.queue_depth, 800);

        let config = Config::parse(
            "self_monitor:\n  enabled: false\n  interval_seconds: 0\n  memory_mb: 64\n  handles: 128\n  disk_mb: 256\n  queue_depth: 0\n",
        )
        .unwrap();
        let options = SelfMonitorOptions::from_config(&config);
        assert!(!options.enabled);
        assert_eq!(options.interval_seconds, 1, "0 应夹到 1 秒");
        assert_eq!(options.memory_mb, 64);
        assert_eq!(options.handles, 128);
        assert_eq!(options.disk_mb, 256);
        assert_eq!(options.queue_depth, 0);

        let invalid =
            Config::parse("self_monitor:\n  memory_mb: nope\n  interval_seconds: bad\n").unwrap();
        let fallback = SelfMonitorOptions::from_config(&invalid);
        assert_eq!(fallback.memory_mb, 512);
        assert_eq!(fallback.interval_seconds, 10);
    }

    #[test]
    fn evaluate_reports_each_threshold_and_honors_zero_disabled() {
        let options = SelfMonitorOptions {
            enabled: true,
            interval_seconds: 10,
            memory_mb: 1,
            handles: 10,
            disk_mb: 1,
            queue_depth: 5,
        };
        let sample = ResourceSample {
            sampled_at: 100,
            memory_rss_bytes: Some(2 * 1024 * 1024),
            handle_count: Some(11),
            disk_used_bytes: Some(2 * 1024 * 1024),
            log_report_queue_depth: 6,
            link_outbox_depth: 7,
        };
        let alert = evaluate(&options, &sample).expect("exceeded");
        assert_eq!(
            alert.exceeded,
            vec![
                "memory_rss_bytes",
                "handle_count",
                "disk_used_bytes",
                "log_report_queue_depth",
                "link_outbox_depth"
            ]
        );
        assert!(
            alert.message.contains("memory_rss_bytes=2097152"),
            "{}",
            alert.message
        );
        assert!(
            alert.message.contains("handle_count=11"),
            "{}",
            alert.message
        );
        let report = sample.to_report(&alert);
        assert_eq!(report.exceeded.len(), 5);
        assert!(
            report.summary.contains("节点资源超阈值"),
            "{}",
            report.summary
        );

        // 未超阈值 → None；等于阈值不算“超过”。
        let ok_sample = ResourceSample {
            sampled_at: 100,
            memory_rss_bytes: Some(1024 * 1024),
            handle_count: Some(10),
            disk_used_bytes: Some(1024 * 1024),
            log_report_queue_depth: 5,
            link_outbox_depth: 5,
        };
        assert!(evaluate(&options, &ok_sample).is_none());

        // 阈值为 0 关闭该项；缺失采样（None）跳过该项。
        let zero = SelfMonitorOptions {
            memory_mb: 0,
            handles: 0,
            disk_mb: 0,
            queue_depth: 0,
            ..options.clone()
        };
        assert!(evaluate(&zero, &sample).is_none());
        let missing = ResourceSample {
            memory_rss_bytes: None,
            handle_count: None,
            disk_used_bytes: None,
            log_report_queue_depth: 5,
            link_outbox_depth: 5,
            ..sample
        };
        assert!(evaluate(&options, &missing).is_none());
    }

    #[test]
    fn collect_samples_os_metrics_and_node_disk_usage() {
        let dir = temp_dir("collect");
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        std::fs::create_dir_all(dir.join("data").join("p")).unwrap();
        std::fs::create_dir_all(dir.join(".atlas").join("state")).unwrap();
        std::fs::create_dir_all(dir.join("plugins")).unwrap();
        std::fs::write(dir.join("logs").join("MCDR.log"), b"1234567890").unwrap();
        std::fs::write(dir.join("data").join("p").join("store.json"), b"{}").unwrap();
        std::fs::write(dir.join(".atlas").join("state").join("outbox.cbor"), b"abc").unwrap();
        // plugins/ 不计入节点自有目录占用。
        std::fs::write(dir.join("plugins").join("big.bin"), vec![0u8; 4096]).unwrap();
        assert_eq!(disk_used_bytes(&dir), 10 + 2 + 3);

        let sample = collect(&dir, 7, 3);
        assert!(sample.sampled_at > 0);
        assert_eq!(sample.disk_used_bytes, Some(15));
        assert_eq!(sample.log_report_queue_depth, 7);
        assert_eq!(sample.link_outbox_depth, 3);
        #[cfg(any(windows, unix))]
        {
            assert!(
                sample.memory_rss_bytes.unwrap_or(0) > 0,
                "RSS 应可采集：{sample:?}"
            );
            assert!(
                sample.handle_count.unwrap_or(0) > 0,
                "句柄数应可采集：{sample:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
