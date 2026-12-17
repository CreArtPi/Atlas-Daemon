//! 解析器基准：生成样本、跑吞吐、测单行 P99。

use std::time::Instant;

use crate::encoding::{decode_line_bytes, LineSplitter};
use crate::parser::{parse_decoded, parse_stream};

/// 基准结果。
#[derive(Debug, Clone)]
pub struct BenchReport {
    pub lines: usize,
    pub bytes: usize,
    pub gen_ms: f64,
    pub parse_ms: f64,
    pub lines_per_sec: f64,
    pub mb_per_sec: f64,
    pub p99_us: f64,
}

/// 生成样本流：约九成 UTF-8 行（INFO/WARN/ERROR），一成 GBK 行（玩家中文消息）。
pub fn generate_sample(lines: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(lines * 64);
    for i in 0..lines {
        let sec = i % 60;
        let n = i % 100;
        let line = match i % 10 {
            0 => format!(
                "[12:00:{sec:02}] [Server thread/WARN]: Can't keep up! Is the server overloaded? Running {n}ms or {n} ticks behind\n"
            ),
            1 => format!("[12:00:{sec:02}] [Server thread/ERROR]: Failed to load player data for player_{n}\n"),
            _ => format!("[12:00:{sec:02}] [Server thread/INFO]: Player{n} joined the game\n"),
        };
        out.extend_from_slice(line.as_bytes());
        if i % 10 == 9 {
            let gbk = format!("[12:00:{sec:02}] [Server thread/INFO]: 玩家{n} 加入了游戏\n");
            let (cow, _, _) = encoding_rs::GB18030.encode(&gbk);
            out.extend_from_slice(&cow);
        }
    }
    out
}

/// 运行基准：`lines` 为样本行数，`repeat` 为吞吐重复次数（取最好成绩），`latency_sample` 为 P99 采样行数。
pub fn run(lines: usize, repeat: usize, latency_sample: usize) -> BenchReport {
    let t0 = Instant::now();
    let sample = generate_sample(lines);
    let gen_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let bytes = sample.len();

    let mut best_parse_ms = f64::MAX;
    let mut parsed_total = 0usize;
    for _ in 0..repeat.max(1) {
        let t = Instant::now();
        let parsed = parse_stream(&sample);
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        parsed_total = parsed.len();
        if ms < best_parse_ms {
            best_parse_ms = ms;
        }
    }

    // 单行延迟：逐行 decode + parse，取 P99（微秒）。
    let mut splitter = LineSplitter::new();
    let mut raw_lines = splitter.push(&sample);
    if let Some(last) = splitter.finish() {
        raw_lines.push(last);
    }
    let mut lat_us: Vec<f64> = Vec::new();
    for raw in raw_lines.iter().take(latency_sample) {
        let t = Instant::now();
        let d = decode_line_bytes(raw);
        let _ = parse_decoded(&d.text, d.encoding, d.had_errors);
        lat_us.push(t.elapsed().as_nanos() as f64 / 1000.0);
    }
    lat_us.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p99_us = if lat_us.is_empty() {
        0.0
    } else {
        let idx = ((lat_us.len() as f64 * 0.99).ceil() as usize).clamp(1, lat_us.len()) - 1;
        lat_us[idx]
    };

    let secs = best_parse_ms / 1000.0;
    BenchReport {
        lines: parsed_total,
        bytes,
        gen_ms,
        parse_ms: best_parse_ms,
        lines_per_sec: parsed_total as f64 / secs,
        mb_per_sec: (bytes as f64 / 1024.0 / 1024.0) / secs,
        p99_us,
    }
}
