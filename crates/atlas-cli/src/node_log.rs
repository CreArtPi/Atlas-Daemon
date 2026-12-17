//! 节点本地运行日志的落盘与保留（FR-CAP-02 / AC-CAP-02 原型，CAP-02）。
//!
//! 范围（当前原型）：节点本地**运行日志**落 `logs/MCDR.log`（MCDR 原位路径）；跨服追踪日志与
//! 审计日志尚未由节点产生，暂不落盘（待后续增量）。
//!
//! - 按天切分：当前活动文件固定 `logs/MCDR.log`；日期变化（UTC 日期）或活动文件将超过
//!   `node_logs.max_file_mb` 时，把活动文件改名为 `logs/MCDR-<YYYY-MM-DD>.log`（同日重复加 `-2`、`-3`
//!   后缀）并新建活动文件；
//! - 双阈值保留：`node_logs.retention_days`（超过天数的轮转文件删除）与 `node_logs.max_storage_mb`
//!   （`logs/` 目录总占用硬约束；从最旧轮转文件开始删，直到满足）；清理只在本模块写入时触发
//!   （单线程主循环，无后台任务，不阻塞主循环）；
//! - 容量为硬约束：清理后仍放不下（或活动文件本身已满且无可删轮转文件）时不再写入，进入**降级**：
//!   打印一次 `[node-log]` 告警、累计 `dropped_lines`，主循环与日志上报不受影响；
//! - 写入失败（磁盘满/权限等）：本行丢弃、累计 `write_errors`、首次失败打印一次告警并降级；
//!   不重试、不阻塞、不抛出；
//! - 配置键位于 `.atlas/node.yml` 的 `node_logs:` 段（`enabled`/`retention_days`/`max_storage_mb`/
//!   `max_file_mb`），**不复用模块侧的 `log.*` 配置键**；两侧保留策略互不影响。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use atlas_core::config::Config;

/// 节点本地日志保留配置（`.atlas/node.yml` 的 `node_logs:` 段）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeLogOptions {
    /// 是否写本地运行日志（默认 true；关闭不影响链路上报）。
    pub enabled: bool,
    /// 轮转文件保留天数（默认 7；超期删除）。
    pub retention_days: u32,
    /// `logs/` 目录总占用上限（默认 64 MiB；硬约束）。
    pub max_storage_bytes: u64,
    /// 单个活动文件上限（默认 16 MiB；超过即轮转）。
    pub max_file_bytes: u64,
}

impl Default for NodeLogOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: 7,
            max_storage_bytes: 64 * 1024 * 1024,
            max_file_bytes: 16 * 1024 * 1024,
        }
    }
}

impl NodeLogOptions {
    /// 从 `.atlas/node.yml` 文本读取；缺失/非法用默认值并夹到安全范围。
    pub fn from_node_config(text: &str) -> Self {
        let defaults = Self::default();
        let Ok(config) = Config::parse(text) else {
            return defaults;
        };
        let retention_days = config
            .get_i64("node_logs.retention_days")
            .map(|value| value.clamp(1, 3650) as u32)
            .unwrap_or(defaults.retention_days);
        let max_storage_mb = config
            .get_i64("node_logs.max_storage_mb")
            .map(|value| value.clamp(1, 1_048_576) as u64)
            .unwrap_or(defaults.max_storage_bytes / (1024 * 1024));
        let max_file_mb = config
            .get_i64("node_logs.max_file_mb")
            .map(|value| value.clamp(1, 1_048_576) as u64)
            .unwrap_or(defaults.max_file_bytes / (1024 * 1024));
        let max_storage_mb = max_storage_mb.max(max_file_mb);
        Self {
            enabled: config
                .get_bool("node_logs.enabled")
                .unwrap_or(defaults.enabled),
            retention_days,
            max_storage_bytes: max_storage_mb * 1024 * 1024,
            max_file_bytes: max_file_mb * 1024 * 1024,
        }
    }
}

/// 活动日志文件名（MCDR 原位）。
pub const ACTIVE_LOG_NAME: &str = "MCDR.log";
const ROTATED_PREFIX: &str = "MCDR-";

/// 节点本地运行日志写入器（单线程使用；所有失败只降级/计数，不抛出、不阻塞）。
#[derive(Debug)]
pub struct NodeLogWriter {
    dir: PathBuf,
    options: NodeLogOptions,
    /// 当前活动文件对应的 UTC 日期（`YYYY-MM-DD`）。
    active_date: String,
    /// 容量降级：已停止写本地日志（达到容量上限）。
    degraded: bool,
    /// 写入失败次数。
    write_errors: u64,
    /// 因容量上限/写入失败被丢弃的行数。
    dropped_lines: u64,
}

impl NodeLogWriter {
    /// 创建写入器；目录不存在时创建（失败则进入降级并告警）。
    pub fn new(dir: PathBuf, options: NodeLogOptions, now_secs: i64) -> Self {
        let mut writer = Self {
            dir,
            options,
            active_date: date_string(now_secs),
            degraded: false,
            write_errors: 0,
            dropped_lines: 0,
        };
        if writer.options.enabled {
            if let Err(error) = fs::create_dir_all(&writer.dir) {
                writer.degrade(&format!(
                    "创建日志目录失败（{}）：{error}",
                    writer.dir.display()
                ));
            }
        }
        writer
    }

    /// 是否已降级（达到容量上限或写失败）。
    pub fn degraded(&self) -> bool {
        self.degraded
    }

    /// 写入失败次数。
    pub fn write_errors(&self) -> u64 {
        self.write_errors
    }

    /// 被丢弃的行数。
    pub fn dropped_lines(&self) -> u64 {
        self.dropped_lines
    }

    /// 当前活动文件路径。
    pub fn active_path(&self) -> PathBuf {
        self.dir.join(ACTIVE_LOG_NAME)
    }

    /// 追加一行（原样 + `\n`）；任何错误都不抛出。
    pub fn write_line(&mut self, now_secs: i64, line: &str) {
        if !self.options.enabled || self.degraded {
            if self.options.enabled {
                self.dropped_lines += 1;
            }
            return;
        }
        let line_bytes = line.len() + 1;
        // 按天切分：日期变化先轮转旧活动文件。
        let today = date_string(now_secs);
        if today != self.active_date {
            self.rotate_for_day_change(now_secs);
            self.active_date = today;
        }
        // 单文件上限：将超限则先轮转。
        let active = self.active_path();
        let active_len = fs::metadata(&active).map(|meta| meta.len()).unwrap_or(0);
        if active_len > 0 && active_len + line_bytes as u64 > self.options.max_file_bytes {
            self.rotate_active();
        }
        // 双阈值清理（时间 + 总容量硬约束）。
        self.prune(now_secs, line_bytes as u64);
        let total = self.dir_total_bytes();
        if total + line_bytes as u64 > self.options.max_storage_bytes {
            self.prune(now_secs, line_bytes as u64);
            if self.dir_total_bytes() + line_bytes as u64 > self.options.max_storage_bytes {
                self.dropped_lines += 1;
                self.degrade(&format!(
                    "本地日志达到容量上限（{} MiB），已停止写入本地日志（不影响日志上报与主循环）",
                    self.options.max_storage_bytes / (1024 * 1024)
                ));
                return;
            }
        }
        match OpenOptions::new().create(true).append(true).open(&active) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(format!("{line}\n").as_bytes()) {
                    self.write_errors += 1;
                    self.dropped_lines += 1;
                    self.degrade(&format!("写入本地运行日志失败：{error}"));
                }
            }
            Err(error) => {
                self.write_errors += 1;
                self.dropped_lines += 1;
                self.degrade(&format!("打开本地运行日志失败：{error}"));
            }
        }
    }

    fn degrade(&mut self, reason: &str) {
        self.degraded = true;
        eprintln!("[node-log] {reason}");
    }

    /// 日期变化：把旧活动文件改名为 `MCDR-<旧日期>.log`（无内容则不动）。
    fn rotate_for_day_change(&mut self, _now_secs: i64) {
        let active = self.active_path();
        if fs::metadata(&active).map(|meta| meta.len()).unwrap_or(0) == 0 {
            return;
        }
        let date = self.active_date.clone();
        self.rename_active_to_rotated(&date);
    }

    /// 活动文件超单文件上限时轮转（当天日期）。
    fn rotate_active(&mut self) {
        let active = self.active_path();
        if fs::metadata(&active).map(|meta| meta.len()).unwrap_or(0) == 0 {
            return;
        }
        let date = date_string_from_active(&active, &self.active_date);
        self.rename_active_to_rotated(&date);
    }

    fn rename_active_to_rotated(&mut self, date: &str) {
        let active = self.active_path();
        let mut target = self.dir.join(format!("{ROTATED_PREFIX}{date}.log"));
        let mut suffix = 2u32;
        while target.exists() {
            target = self
                .dir
                .join(format!("{ROTATED_PREFIX}{date}-{suffix}.log"));
            suffix += 1;
        }
        if let Err(error) = fs::rename(&active, &target) {
            // 改名失败不影响继续写活动文件；记录一次告警但不降级。
            eprintln!(
                "[node-log] 轮转本地日志失败（{} → {}）：{error}",
                active.display(),
                target.display()
            );
        }
    }

    /// 双阈值清理：先删超期轮转文件，再从最旧轮转文件开始删直到总占用（含本次待写入行
    /// `reserve` 字节）不超过容量上限。
    fn prune(&mut self, now_secs: i64, reserve: u64) {
        let rotated = self.rotated_files();
        let cutoff =
            date_string(now_secs.saturating_sub(i64::from(self.options.retention_days) * 86_400));
        for (name, _) in &rotated {
            if rotated_date(name).is_some_and(|date| date.as_str() < cutoff.as_str()) {
                let _ = fs::remove_file(self.dir.join(name));
            }
        }
        // 容量硬约束：从最旧开始删，直到总占用 ≤ 上限（至少保留活动文件以外的轮转文件删除顺序）。
        loop {
            let total = self.dir_total_bytes();
            if total + reserve <= self.options.max_storage_bytes {
                break;
            }
            let remaining: Vec<(String, u64)> = self.rotated_files();
            let Some((oldest, _)) = remaining.first() else {
                break;
            };
            let oldest = oldest.clone();
            if fs::remove_file(self.dir.join(&oldest)).is_err() {
                break;
            }
        }
    }

    /// 轮转文件列表（按文件名升序 = 日期从旧到新；同日 `-2`/`-3` 后缀排在后面）。
    fn rotated_files(&self) -> Vec<(String, u64)> {
        let mut files = Vec::new();
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return files;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(ROTATED_PREFIX) && name.ends_with(".log") {
                let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
                files.push((name, size));
            }
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        files
    }

    /// `logs/` 目录下全部文件的总字节数（含活动文件、轮转文件与其他日志类文件）。
    fn dir_total_bytes(&self) -> u64 {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return 0;
        };
        entries
            .flatten()
            .filter_map(|entry| entry.metadata().ok())
            .filter(|meta| meta.is_file())
            .map(|meta| meta.len())
            .sum()
    }
}

/// 当前活动文件对应的日期：取文件名 `MCDR.log` 无法判断时用传入日期（同日轮转）。
fn date_string_from_active(_path: &Path, active_date: &str) -> String {
    active_date.to_owned()
}

/// 从轮转文件名 `MCDR-YYYY-MM-DD[-N].log` 提取日期。
fn rotated_date(name: &str) -> Option<String> {
    let rest = name.strip_prefix(ROTATED_PREFIX)?.strip_suffix(".log")?;
    let date = rest.get(..10)?;
    let bytes = date.as_bytes();
    let shape_ok = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit());
    shape_ok.then(|| date.to_owned())
}

/// Unix 秒 → UTC 日期 `YYYY-MM-DD`。
pub fn date_string(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// 公历日期换算（Howard Hinnant 算法；days 自 1970-01-01 起）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_log_dir(tag: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("atlas-node-log-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn options_from_node_config_use_defaults_and_clamp() {
        let defaults = NodeLogOptions::from_node_config("");
        assert_eq!(defaults, NodeLogOptions::default());
        let config = NodeLogOptions::from_node_config(
            "node_logs:\n  enabled: false\n  retention_days: 0\n  max_storage_mb: 2\n  max_file_mb: 8\n",
        );
        assert!(!config.enabled);
        assert_eq!(config.retention_days, 1);
        // 单文件上限不得超过总容量（自动抬升总容量）。
        assert_eq!(config.max_storage_bytes, 8 * 1024 * 1024);
        assert_eq!(config.max_file_bytes, 8 * 1024 * 1024);
    }

    #[test]
    fn dates_are_utc_calendar_days() {
        assert_eq!(date_string(0), "1970-01-01");
        assert_eq!(date_string(1_700_000_000), "2023-11-14");
        assert_eq!(date_string(1_735_689_600), "2025-01-01");
    }

    #[test]
    fn writes_lines_rotates_same_day_and_prunes_by_days_and_capacity() {
        let dir = temp_log_dir("retention");
        // 旧轮转文件：超期（2000-01-01）应被清理；其他日志文件占用容量，计入总占用。
        fs::write(dir.join("MCDR-2000-01-01.log"), "old\n").unwrap();
        fs::write(dir.join("trace.log"), "x".repeat(10)).unwrap();
        let options = NodeLogOptions {
            enabled: true,
            retention_days: 7,
            max_storage_bytes: 170,
            max_file_bytes: 80,
        };
        let now = 1_735_689_600; // 2025-01-01 UTC
        let mut writer = NodeLogWriter::new(dir.clone(), options, now);
        for index in 0..8 {
            writer.write_line(now, &format!("line-{index:02}-{}", "x".repeat(10)));
        }
        // 超期文件被删除；活动文件与轮转文件均存在；总占用不超过硬上限；未触发降级（轮转可删）。
        assert!(!dir.join("MCDR-2000-01-01.log").exists());
        assert!(dir.join("MCDR.log").exists());
        let rotated: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with("MCDR-2"))
            .collect();
        assert!(!rotated.is_empty(), "应发生同日轮转：{rotated:?}");
        let total: u64 = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter_map(|entry| entry.metadata().ok())
            .map(|meta| meta.len())
            .sum();
        assert!(total <= 170, "总占用应受硬上限约束：total={total}");
        assert!(!writer.degraded(), "仍可清理轮转文件时不应降级");
        assert_eq!(writer.dropped_lines(), 0);
        let _ = fs::remove_dir_all(&dir);

        // 其他日志类已占用接近上限：单行放不下且无可删轮转 → 硬约束下丢弃该行并降级。
        let capped = temp_log_dir("cap");
        fs::write(capped.join("trace.log"), "x".repeat(110)).unwrap();
        let mut capped_writer = NodeLogWriter::new(
            capped.clone(),
            NodeLogOptions {
                enabled: true,
                retention_days: 7,
                max_storage_bytes: 120,
                max_file_bytes: 120,
            },
            now,
        );
        capped_writer.write_line(now, "line-that-does-not-fit");
        assert!(capped_writer.degraded(), "达到容量上限后应降级");
        assert!(capped_writer.dropped_lines() > 0, "应有被丢弃的行");
        assert!(!capped.join("MCDR.log").exists(), "超限行不应写入");
        let total: u64 = fs::read_dir(&capped)
            .unwrap()
            .flatten()
            .filter_map(|entry| entry.metadata().ok())
            .map(|meta| meta.len())
            .sum();
        assert!(total <= 120, "硬上限不得被突破：total={total}");
        let _ = fs::remove_dir_all(&capped);
    }

    #[test]
    fn day_change_rotates_and_disabled_writes_nothing() {
        let dir = temp_log_dir("daychange");
        let options = NodeLogOptions::default();
        let mut writer = NodeLogWriter::new(dir.clone(), options, 1_735_689_600);
        writer.write_line(1_735_689_600, "day-1");
        writer.write_line(1_735_689_600 + 86_400, "day-2");
        assert!(dir.join("MCDR.log").exists());
        let day_one = dir.join("MCDR-2025-01-01.log");
        assert!(day_one.exists(), "换日应轮转旧活动文件");
        assert_eq!(fs::read_to_string(&day_one).unwrap(), "day-1\n");
        assert_eq!(fs::read_to_string(dir.join("MCDR.log")).unwrap(), "day-2\n");

        let disabled_dir = temp_log_dir("disabled");
        let mut disabled = NodeLogWriter::new(
            disabled_dir.clone(),
            NodeLogOptions {
                enabled: false,
                ..NodeLogOptions::default()
            },
            1_735_689_600,
        );
        disabled.write_line(1_735_689_600, "should-not-write");
        assert!(!disabled_dir.join("MCDR.log").exists());
        assert_eq!(disabled.dropped_lines(), 0);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&disabled_dir);
    }
}
