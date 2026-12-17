//! S0 第 1 条线探针命令行。
//!
//! 子命令：
//! - `bench [--lines N] [--repeat K] [--latency-sample M]`：解析器基准；
//! - `run --mode shell|exec -- <command...>`：接管一个进程并实时打印解析结果；
//! - `xecho [--mixed] [--spawn-child] [--sleeper]`：测试用回显/子进程辅助程序；
//! - `--version`。

use std::io::{BufRead, Write};
use std::process::Stdio;
use std::time::Duration;

use atlas_s0_proc_parse::bench;
use atlas_s0_proc_parse::process::{ProcessConfig, ProcessSession, SpawnMode, StreamKind};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") | Some("-V") => {
            println!("atlas-s0-proc-parse {}", env!("CARGO_PKG_VERSION"));
        }
        Some("bench") => run_bench(&args[1..]),
        Some("run") => run_proc(&args[1..]),
        Some("xecho") => xecho(&args[1..]),
        _ => {
            eprintln!(
                "usage:\n  atlas-s0-proc-parse bench [--lines N] [--repeat K] [--latency-sample M]\n  atlas-s0-proc-parse run --mode shell|exec -- <command...>\n  atlas-s0-proc-parse xecho [--mixed] [--spawn-child] [--sleeper]\n  atlas-s0-proc-parse --version"
            );
            std::process::exit(2);
        }
    }
}

fn flag_value(args: &[String], name: &str, default: usize) -> usize {
    args.windows(2)
        .find(|w| w[0] == name)
        .and_then(|w| w[1].parse().ok())
        .unwrap_or(default)
}

fn run_bench(args: &[String]) {
    let lines = flag_value(args, "--lines", 100_000);
    let repeat = flag_value(args, "--repeat", 3);
    let latency_sample = flag_value(args, "--latency-sample", 10_000);
    let report = bench::run(lines, repeat, latency_sample);
    println!("lines={}", report.lines);
    println!("bytes={}", report.bytes);
    println!("gen_ms={:.2}", report.gen_ms);
    println!("parse_ms={:.2}", report.parse_ms);
    println!("lines_per_sec={:.0}", report.lines_per_sec);
    println!("mb_per_sec={:.2}", report.mb_per_sec);
    println!("p99_us={:.2}", report.p99_us);
}

fn run_proc(args: &[String]) {
    let mut mode = SpawnMode::Shell;
    let mut command: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                if let Some(v) = args.get(i + 1) {
                    mode = if v == "exec" {
                        SpawnMode::Exec
                    } else {
                        SpawnMode::Shell
                    };
                    i += 2;
                    continue;
                }
            }
            "--" => {
                command = args[i + 1..].to_vec();
                break;
            }
            other => {
                command.push(other.to_owned());
                i += 1;
                continue;
            }
        }
        i += 1;
    }
    if command.is_empty() {
        eprintln!("run: missing command after `--`");
        std::process::exit(2);
    }
    let cfg = match mode {
        SpawnMode::Shell => ProcessConfig::shell(command.join(" ")),
        SpawnMode::Exec => {
            let mut it = command.into_iter();
            let program = it.next().unwrap();
            ProcessConfig::exec(program, it.collect::<Vec<_>>())
        }
    };
    let mut session = match ProcessSession::spawn(&cfg) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("run: spawn failed: {e}");
            std::process::exit(1);
        }
    };
    println!("[probe] spawned pid={} mode={:?}", session.pid(), mode);

    // 把本进程 stdin 的每一行转给子进程。
    let tx = session.stdin_sender();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    while let Some(pl) = session.next_line() {
        let tag = match pl.stream {
            StreamKind::Stdout => "stdout",
            StreamKind::Stderr => "stderr",
        };
        let level = format!("{:?}", pl.line.level);
        println!("[{tag}][{level}] {}", pl.line.raw);
    }
    match session.wait() {
        Ok(status) => println!("[probe] exit={status}"),
        Err(e) => eprintln!("[probe] wait failed: {e}"),
    }
}

fn xecho(args: &[String]) {
    let has = |name: &str| args.iter().any(|a| a == name);
    if has("--sleeper") {
        std::thread::sleep(Duration::from_secs(30));
        return;
    }
    if has("--spawn-child") {
        // 给探针留出把父进程挂进 Job Object / 进程组的时间，避免孙进程漏网。
        std::thread::sleep(Duration::from_millis(300));
        let exe = std::env::current_exe().expect("current_exe");
        let child = std::process::Command::new(exe)
            .args(["xecho", "--sleeper"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleeper child");
        println!("CHILD {}", child.id());
        let _ = std::io::stdout().flush();
        std::thread::sleep(Duration::from_secs(30));
        return;
    }
    if has("--mixed") {
        let mut out = std::io::stdout();
        let _ = out.write_all("utf8-中文\n".as_bytes());
        let (cow, _, _) = encoding_rs::GB18030.encode("gbk-中文\n");
        let _ = out.write_all(&cow);
        let _ = out.flush();
    }
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        match line {
            Ok(l) => {
                println!("echo:{l}");
                let _ = std::io::stdout().flush();
            }
            Err(_) => break,
        }
    }
}
