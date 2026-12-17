//! S0 第 3 条线探针命令行：运行 wasmtime 沙箱基准并打印结果。
//!
//! 用法：`cargo run --manifest-path spike/wasm-host/Cargo.toml [--release]`。

use atlas_s0_wasm_host::bench::{run, WASMTIME_VERSION};

fn main() {
    println!(
        "atlas-s0-wasm-host {} (S0 line 3 probe: wasmtime {WASMTIME_VERSION}, default-features=false)",
        env!("CARGO_PKG_VERSION"),
    );
    if cfg!(debug_assertions) {
        println!("（debug 构建；数字为单机单线程实测，用于选型对比）");
    } else {
        println!("（release 构建；数字为单机单线程实测，用于选型对比）");
    }
    match run() {
        Ok(report) => {
            println!();
            println!("[边界与往返]");
            println!("空调用往返 add(1,2)：{:.1} ns/次", report.add_roundtrip_ns);
            println!(
                "带宿主函数调用 handle_len(handle)：{:.1} ns/次",
                report.handle_call_ns
            );
            println!(
                "1 MiB payload 校验和（句柄路径，payload 留在宿主内存）：{:.1} µs/次（宿主直接计算基线 {:.1} µs/次）",
                report.handle_1mib_checksum_us, report.host_1mib_checksum_us
            );
            println!(
                "1 MiB payload 跨边界路径：宿主写入线性内存 {:.1} µs + wasm 内校验 {:.1} µs = {:.1} µs/次",
                report.write_1mib_us,
                report.mem_1mib_checksum_us,
                report.write_1mib_us + report.mem_1mib_checksum_us
            );
            println!();
            println!("[CPU 时间配额]");
            println!(
                "epoch interruption（tick=5ms, deadline=2）：无界循环 {:.1} ms 后被中断，trap={}",
                report.epoch_interrupt_ms, report.epoch_trap_kind
            );
            println!(
                "fuel（5,000,000 单位）：无界循环 {:.1} µs 后耗尽，trap={}",
                report.fuel_trap_us, report.fuel_trap_kind
            );
            println!();
            println!("[调用深度 / 栈配额]");
            println!(
                "默认栈：递归 {} 层成功；{} 层触发 trap={}",
                report.recurse_ok_depth, report.recurse_fail_depth, report.recurse_fail_kind
            );
            println!(
                "max_wasm_stack=64 KiB：recurse(50_000) → {}",
                report.recurse_limited_kind
            );
            println!();
            println!("[trap 恢复 / 实例重建]");
            println!(
                "unreachable trap 后同实例继续调用：{}",
                if report.trap_after_call_works {
                    "可继续调用"
                } else {
                    "不可继续调用"
                }
            );
            println!(
                "Linker::instantiate 重建实例：{:.1} µs/次",
                report.instance_rebuild_us
            );
            println!();
            println!("[内存上限]");
            println!(
                "初始 16 页（1 MiB）、上限 17 页：grow(1) → {}；再 grow(1) → {}（-1 表示被配额拒绝）",
                report.grow_first_result, report.grow_limit_result
            );
            println!("越界读 read_byte(1200000)：trap={}", report.oob_trap_kind);
            println!();
            println!("结论与对 FR-PLG-15 / FR-PLG-16 / S0 的建议见 spike/wasm-host/REPORT.md");
        }
        Err(error) => {
            eprintln!("probe failed: {error}");
            std::process::exit(1);
        }
    }
}
