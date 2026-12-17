//! 节点日志条目上报（FR-XS-16 原型）：采集、容量/溢出、隐私过滤、截断与限速预算。
//!
//! 主循环采集三类来源，经链路线程入队/限速后以 `log.entry@v1`（P1 日志类事件）上报模块：
//! - 托管服务端原始行（`mcdr.general_info` 的 `Info::raw`，`source.component = "server"`）；
//! - 插件日志（`atlas.log`，`source.component = "plugin:<id>"`）；
//! - 节点自身运行输出（`[MCDR] ...` 消息，`source.component = "node"`）。
//!
//! `log_format` 取当前生效的 `handler` 标识（模块据此选择提取规则）；`thread` 对服务端行从
//! `[thread/LEVEL]` 前缀解析，插件/节点行分别用 `plugin:<id>` 与 `main`；`severity` 取日志等级；
//! `raw_line` 保留完整原文，仅超过 `log_report.max_line_bytes` 时按 UTF-8 字符边界截断并置
//! `truncated=true`。`log_report.privacy_filter=true` 时玩家聊天行（`<player> message`）不上报
//! 且计入 `filtered`，本地输出不受影响。
//!
//! 容量与溢出：队列上限 `log_report.max_queue`；满时丢弃**最旧**条目并计数 `dropped`（P1 允许丢弃）。
//! 速率：令牌桶 `log_report.rate_per_second`（容量 1 秒突发），链路线程按节拍取令牌发送。

use std::collections::VecDeque;

use atlas_core::config::Config;
use atlas_core::event::Info;

/// 日志上报配置（来自 `config.yml` 的 `log_report:` 段；缺省值见 [`Default`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogReportOptions {
    /// 是否启用（同时决定 Hello 是否上报 `log.report@1` 能力）。
    pub enabled: bool,
    /// 单条 `raw_line` 字节上限（超过即截断并置 `truncated`）。
    pub max_line_bytes: usize,
    /// 本地待上报队列容量（满时丢弃最旧）。
    pub max_queue: usize,
    /// 每秒最多上报条数（令牌桶容量 = 1 秒）。
    pub rate_per_second: u32,
    /// 玩家聊天等敏感行不上报。
    pub privacy_filter: bool,
    /// 单批最多条数（≥2 时经 `BATCH` 批次帧发送；1 = 逐条发送）。
    pub batch_size: usize,
}

impl Default for LogReportOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            max_line_bytes: 8192,
            max_queue: 1000,
            rate_per_second: 200,
            privacy_filter: false,
            batch_size: 16,
        }
    }
}

impl LogReportOptions {
    /// 从节点配置读取；非法/越界值夹到安全范围，缺失用默认值。
    pub fn from_config(config: &Config) -> Self {
        let defaults = Self::default();
        Self {
            enabled: config
                .get_bool("log_report.enabled")
                .unwrap_or(defaults.enabled),
            max_line_bytes: config
                .get_i64("log_report.max_line_bytes")
                .map(|value| value.clamp(64, 1_048_576) as usize)
                .unwrap_or(defaults.max_line_bytes),
            max_queue: config
                .get_i64("log_report.max_queue")
                .map(|value| value.clamp(1, 100_000) as usize)
                .unwrap_or(defaults.max_queue),
            rate_per_second: config
                .get_i64("log_report.rate_per_second")
                .map(|value| value.clamp(1, 100_000) as u32)
                .unwrap_or(defaults.rate_per_second),
            privacy_filter: config
                .get_bool("log_report.privacy_filter")
                .unwrap_or(defaults.privacy_filter),
            batch_size: config
                .get_i64("log_report.batch_size")
                .map(|value| value.clamp(1, 64) as usize)
                .unwrap_or(defaults.batch_size),
        }
    }
}

/// 一条待上报的日志草稿（主循环采集 → 链路线程排队/限速/截断 → `log.entry@v1`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogDraft {
    /// 来源组件：`server` / `node` / `plugin:<id>`。
    pub component: String,
    /// 日志等级：`info` / `warn` / `error`。
    pub severity: String,
    /// 原始行全文（截断在信封构建时进行）。
    pub raw_line: String,
    /// 所在线程（服务端行从日志前缀解析；插件=`plugin:<id>`；节点=`main`）。
    pub thread: String,
    /// 日志格式标识（当前 `handler`）。
    pub log_format: String,
    /// 发生时间（Unix 秒，源本地 UTC）。
    pub ts_event: i64,
    /// 玩家聊天等敏感行（仅 `privacy_filter` 启用时影响上报）。
    pub sensitive: bool,
}

impl LogDraft {
    /// 托管服务端原始行：`raw_line = info.raw`；线程/等级从 `[thread/LEVEL]` 解析；
    /// 敏感行用 `<player> message` 判定。
    pub fn from_server_info(info: &Info, handler: &str, ts_event: i64) -> Self {
        let (thread, severity) = parse_thread_and_level(&info.raw);
        Self {
            component: "server".to_owned(),
            severity,
            raw_line: info.raw.clone(),
            thread,
            log_format: handler.to_owned(),
            ts_event,
            sensitive: atlas_core::node::parse_player_chat(&info.message).is_some(),
        }
    }

    /// 插件日志（`atlas.log`）：组件 `plugin:<id>`；等级 0/1/2 → info/warn/error。
    pub fn from_plugin_log(
        plugin_id: &str,
        level: i32,
        message: &str,
        handler: &str,
        ts_event: i64,
    ) -> Self {
        let severity = match level {
            1 => "warn",
            2 => "error",
            _ => "info",
        };
        Self {
            component: format!("plugin:{plugin_id}"),
            severity: severity.to_owned(),
            raw_line: message.to_owned(),
            thread: format!("plugin:{plugin_id}"),
            log_format: handler.to_owned(),
            ts_event,
            sensitive: false,
        }
    }

    /// 节点自身运行输出（`[MCDR] ...` 消息）：组件 `node`；线程 `main`。
    pub fn from_node_message(message: &str, handler: &str, ts_event: i64) -> Self {
        Self {
            component: "node".to_owned(),
            severity: "info".to_owned(),
            raw_line: message.to_owned(),
            thread: "main".to_owned(),
            log_format: handler.to_owned(),
            ts_event,
            sensitive: false,
        }
    }
}

/// 从 `[HH:MM:SS] [thread/LEVEL]: ...` 前缀解析线程名与等级；无法解析时回退
/// `("server", "info")`。等级映射：WARN/WARNING→warn，ERROR/SEVERE/FATAL→error，其余→info。
pub fn parse_thread_and_level(raw_line: &str) -> (String, String) {
    let fallback = || ("server".to_owned(), "info".to_owned());
    let Some((_, rest)) = raw_line.split_once("] [") else {
        return fallback();
    };
    let Some((section, _)) = rest.split_once("]:") else {
        return fallback();
    };
    let Some((thread, level)) = section.split_once('/') else {
        return fallback();
    };
    let thread = thread.trim();
    let level = level.trim();
    if thread.is_empty() || level.is_empty() {
        return fallback();
    }
    let severity = match level.to_ascii_uppercase().as_str() {
        "WARN" | "WARNING" => "warn",
        "ERROR" | "SEVERE" | "FATAL" => "error",
        _ => "info",
    };
    (thread.to_owned(), severity.to_owned())
}

/// 按字节上限截断单行（保持 UTF-8 字符边界）；返回 `(文本, 是否截断)`。
pub fn truncate_line(raw_line: &str, max_bytes: usize) -> (String, bool) {
    if raw_line.len() <= max_bytes {
        return (raw_line.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !raw_line.is_char_boundary(end) {
        end -= 1;
    }
    (raw_line[..end].to_owned(), true)
}

/// 速率预算（令牌桶）：容量 = 1 秒速率；按经过毫秒数补充；`try_take` 取 1 条配额。
#[derive(Debug, Clone)]
pub struct RateBudget {
    tokens: f64,
    rate_per_second: u32,
}

impl RateBudget {
    pub fn new(rate_per_second: u32) -> Self {
        let rate_per_second = rate_per_second.max(1);
        Self {
            tokens: rate_per_second as f64,
            rate_per_second,
        }
    }

    /// 按经过毫秒数补充令牌（上限 = 1 秒速率）。
    pub fn refill(&mut self, elapsed_ms: u64) {
        let capacity = self.rate_per_second as f64;
        self.tokens =
            (self.tokens + elapsed_ms as f64 * self.rate_per_second as f64 / 1000.0).min(capacity);
    }

    /// 取 1 条配额；不足返回 `false`。
    pub fn try_take(&mut self) -> bool {
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// 当前可用配额（测试/诊断）。
    #[cfg(test)]
    pub fn available(&self) -> usize {
        self.tokens.floor() as usize
    }
}

/// 本地日志上报队列：容量上限 + 满时丢最旧 + 隐私过滤 + 丢弃/过滤计数。
#[derive(Debug, Default)]
pub struct LogQueue {
    entries: VecDeque<LogDraft>,
    dropped: u64,
    filtered: u64,
}

impl LogQueue {
    pub fn push(&mut self, draft: LogDraft, options: &LogReportOptions) {
        if !options.enabled {
            return;
        }
        if options.privacy_filter && draft.sensitive {
            self.filtered += 1;
            return;
        }
        if self.entries.len() >= options.max_queue.max(1) {
            self.entries.pop_front();
            self.dropped += 1;
        }
        self.entries.push_back(draft);
    }

    pub fn pop_front(&mut self) -> Option<LogDraft> {
        self.entries.pop_front()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 因队列满被丢弃的最旧条目数。
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// 因隐私过滤未上报的条目数。
    pub fn filtered(&self) -> u64 {
        self.filtered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server_draft(raw: &str, message: &str) -> LogDraft {
        LogDraft::from_server_info(
            &Info {
                raw: raw.to_owned(),
                source: atlas_core::event::InfoSource::Server,
                player: None,
                message: message.to_owned(),
            },
            "vanilla",
            100,
        )
    }

    #[test]
    fn options_from_config_use_defaults_and_clamp() {
        let defaults = LogReportOptions::from_config(&Config::default());
        assert_eq!(defaults, LogReportOptions::default());
        let config = Config::parse(
            "log_report:\n  enabled: false\n  max_line_bytes: 1\n  max_queue: 0\n  rate_per_second: 0\n  privacy_filter: true\n  batch_size: 999\n",
        )
        .unwrap();
        let options = LogReportOptions::from_config(&config);
        assert!(!options.enabled);
        assert_eq!(options.max_line_bytes, 64);
        assert_eq!(options.max_queue, 1);
        assert_eq!(options.rate_per_second, 1);
        assert!(options.privacy_filter);
        assert_eq!(options.batch_size, 64);
    }

    #[test]
    fn parses_thread_level_and_truncates_on_utf8_boundary() {
        assert_eq!(
            parse_thread_and_level("[12:00:00] [Server thread/INFO]: hi"),
            ("Server thread".to_owned(), "info".to_owned())
        );
        assert_eq!(
            parse_thread_and_level("[12:00:00] [Server thread/WARN]: hi"),
            ("Server thread".to_owned(), "warn".to_owned())
        );
        assert_eq!(
            parse_thread_and_level("[12:00:00] [Async Chat Thread - #1/ERROR]: boom"),
            ("Async Chat Thread - #1".to_owned(), "error".to_owned())
        );
        assert_eq!(
            parse_thread_and_level("plain line without prefix"),
            ("server".to_owned(), "info".to_owned())
        );

        assert_eq!(truncate_line("hello", 5), ("hello".to_owned(), false));
        assert_eq!(truncate_line("hello", 3), ("hel".to_owned(), true));
        // 多字节字符不截断成半个字符：`中` 占 3 字节，上限 4 → 保留 1 个字符。
        let (text, truncated) = truncate_line("中文字", 4);
        assert_eq!(text, "中");
        assert!(truncated);
    }

    #[test]
    fn queue_drops_oldest_overflows_and_filters_sensitive() {
        let options = LogReportOptions {
            enabled: true,
            max_line_bytes: 128,
            max_queue: 2,
            rate_per_second: 10,
            privacy_filter: false,
            batch_size: 16,
        };
        let mut queue = LogQueue::default();
        queue.push(
            server_draft("[12:00:00] [Server thread/INFO]: one", "one"),
            &options,
        );
        queue.push(
            server_draft("[12:00:00] [Server thread/INFO]: two", "two"),
            &options,
        );
        queue.push(
            server_draft("[12:00:00] [Server thread/INFO]: three", "three"),
            &options,
        );
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.dropped(), 1);
        assert_eq!(
            queue.pop_front().unwrap().raw_line,
            "[12:00:00] [Server thread/INFO]: two"
        );
        assert_eq!(
            queue.pop_front().unwrap().raw_line,
            "[12:00:00] [Server thread/INFO]: three"
        );
        assert!(queue.is_empty());

        // 隐私过滤：玩家聊天行被跳过并计数；普通行照常入队。
        let filtered_options = LogReportOptions {
            privacy_filter: true,
            ..options
        };
        let mut queue = LogQueue::default();
        queue.push(
            server_draft(
                "[12:00:00] [Server thread/INFO]: <Alice> hello there",
                "<Alice> hello there",
            ),
            &filtered_options,
        );
        queue.push(
            server_draft("[12:00:00] [Server thread/INFO]: plain", "plain"),
            &filtered_options,
        );
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.filtered(), 1);
        assert_eq!(queue.dropped(), 0);
        assert_eq!(
            queue.pop_front().unwrap().raw_line,
            "[12:00:00] [Server thread/INFO]: plain"
        );

        // 关闭上报：不入队。
        let disabled = LogReportOptions {
            enabled: false,
            ..options
        };
        let mut queue = LogQueue::default();
        queue.push(
            server_draft("[12:00:00] [Server thread/INFO]: x", "x"),
            &disabled,
        );
        assert!(queue.is_empty());
        assert_eq!(queue.dropped(), 0);
    }

    #[test]
    fn rate_budget_refills_and_caps() {
        let mut budget = RateBudget::new(100);
        assert_eq!(budget.available(), 100);
        for _ in 0..100 {
            assert!(budget.try_take());
        }
        assert!(!budget.try_take());
        budget.refill(10); // 100/s * 10ms = 1
        assert_eq!(budget.available(), 1);
        assert!(budget.try_take());
        assert!(!budget.try_take());
        budget.refill(10_000); // 上限 = 1 秒速率
        assert_eq!(budget.available(), 100);
    }

    #[test]
    fn drafts_cover_server_plugin_and_node_sources() {
        let server = server_draft("[12:00:00] [Server thread/WARN]: careful", "careful");
        assert_eq!(server.component, "server");
        assert_eq!(server.severity, "warn");
        assert_eq!(server.thread, "Server thread");
        assert_eq!(server.log_format, "vanilla");
        assert!(!server.sensitive);

        let plugin = LogDraft::from_plugin_log("demo", 2, "boom", "vanilla", 200);
        assert_eq!(plugin.component, "plugin:demo");
        assert_eq!(plugin.severity, "error");
        assert_eq!(plugin.thread, "plugin:demo");
        assert_eq!(plugin.log_format, "vanilla");

        let node = LogDraft::from_node_message("[MCDR] 已加载插件 `demo`", "vanilla", 300);
        assert_eq!(node.component, "node");
        assert_eq!(node.thread, "main");
        assert_eq!(node.severity, "info");
        assert_eq!(node.ts_event, 300);
    }
}
