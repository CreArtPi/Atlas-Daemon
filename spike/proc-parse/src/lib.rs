//! S0 第 1 条线探针：子进程接管与日志解析。
//!
//! 对应《Atlas-MCDR-rust》§7.1 S0 第 1 条线的四项内容：
//! 子进程接管（shell 与 exec 两种形态）、stdin 并发写、stdout 与 stderr 行解析、
//! UTF-8 与 GBK 混合编码容错、进程树强制终止（Windows Job Object 与 Linux 进程组）。
//! 本 crate 是 spike 原型，不进主干功能代码；稳定后按职责迁入 `crates/mcdr-core`。

pub mod bench;
pub mod encoding;
pub mod parser;
pub mod process;
