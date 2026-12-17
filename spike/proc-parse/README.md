# atlas-s0-proc-parse（S0 第 1 条线探针）

对应《Atlas-MCDR-rust》§7.1 S0 第 1 条线：子进程接管（shell 与 exec 两种形态）、stdin 并发写、stdout 与 stderr 行解析、UTF-8 与 GBK 混合编码容错、进程树强制终止（Windows Job Object 与 Linux 进程组）。

本 crate 是 spike 原型，不进主干功能代码；稳定后按职责迁入 `crates/atlas-core`。

## 运行

```powershell
cd spike/proc-parse
cargo test
cargo run --release -- bench --lines 200000 --repeat 3
cargo run -- run --mode exec -- <program> <args...>
cargo run -- run --mode shell -- "echo hello"
```

`xecho` 是测试辅助子命令：`--mixed` 先输出一行 UTF-8 与一行 GBK 再回显 stdin；`--spawn-child` 派生一个 30 秒休眠的孙进程并打印 `CHILD <pid>`；`--sleeper` 仅休眠。

## 基准结果（本机实测）

环境：Windows，Rust 1.98.0，`--release`，`bench --lines 200000 --repeat 3`（3 次取最好成绩；样本含 10% GBK 行，逻辑行 200,000、实际 220,000 行）。

| 指标 | 实测 |
|---|---|
| 行数 | 220,000 |
| 字节数 | 13,896,000 |
| 生成耗时 | 40.58 ms |
| 解析耗时（含切行 + 解码 + 解析） | 96.38 ms |
| 吞吐 | 约 2,282,714 行/秒；137.51 MB/秒 |
| 单行 P99（10,000 行采样） | 0.40 µs |

对照《Atlas-MCDR-rust》§3.3 的日志解析吞吐验收门槛（不低于 20,000 行/秒），本探针在纯解析路径上有两个数量级余量；该数字不含进程 IO、插件分发与同步裁决，正式性能基线仍须按 S0 出口要求补齐测试机硬件规格。

## 测试覆盖（18 个，全部通过）

- `tests/encoding.rs`（7）：UTF-8、GBK（含硬编码 GBK 字节 `C4 E3 BA C3`）、逐行混合流、CRLF/LF 混用、无换行结尾、有损解码标记、UTF-8 BOM、切行跨块。
- `tests/parser.rs`（7）：`[HH:MM:SS] [Thread/LEVEL]: message` 与 `[HH:MM:SS] [LEVEL]: message`、非时间方括号、畸形行保留原文、GBK 行解析、10 万字符超长行、空行保留。
- `tests/process.rs`（4）：shell 形态启动与读输出、exec 形态 + 4 线程×25 行并发 stdin 写、UTF-8/GBK 混合输出端到端解码、`--spawn-child` 孙进程随进程树终止（Windows `tasklist` 校验无残留）。

## 设计说明与已知边界

- 混合编码按行判定：整行合法 UTF-8 优先，否则按 GB18030（GBK 超集）无损解码；两者都失败时按 UTF-8 有损解码并置 `had_errors`。同一行内混用两种编码无法无损还原，按有损处理。
- 时间戳只认行首 `[HH:MM:SS]`；其他前缀保留原文，等级为 `Unknown`，不丢行。
- Windows：spawn 后立即把子进程挂入 Job Object（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`，终止用 `TerminateJobObject`）。对瞬间退出的短命令，attach 失败时先 `try_wait`：已退出则跳过树管理，仍存活则报错并清理。极端竞态（子进程在 attach 前已派生孙进程）在 `--spawn-child` 场景用 300 ms 启动延迟规避；正式实现应改为 `CREATE_SUSPENDED` 后先挂 job 再恢复，或由父进程先入 job 再派生。
- Unix：`process_group(0)` 让子进程自成进程组，终止用 `killpg(SIGKILL)`；本次在 Windows 环境实测，Unix 路径仅做条件编译。
- stdin 写入经通道串行化：公开的 `stdin_sender()` 可在多线程并发 send，内部写入线程保证逐行写与 flush；`close_stdin()` 向子进程发 EOF。
- 帧协议、握手、模块对接不在本条线范围（S0 第 4 条线）；事件/命令树/权限等不在本条线范围（M0）。
