//! S0 第 3 条线基准：往返开销、跨边界拷贝、CPU/内存/调用深度配额、trap 恢复与重建。
//!
//! 所有数字为单机单线程实测（debug 构建；`cargo run --release` 会更快），用于选型对比而非绝对性能承诺。

use std::hint::black_box;
use std::time::Instant;

use crate::{sample_payload, Probe, ProbeConfig, ProbeError};

/// 探针依赖的 wasmtime 版本（与 Cargo.toml 保持一致）。
pub const WASMTIME_VERSION: &str = "51.0.1";

/// 一次完整基准的结果。
#[derive(Debug, Clone)]
pub struct BenchReport {
    /// 空调用往返（`add(1, 2)`），ns/次。
    pub add_roundtrip_ns: f64,
    /// 带宿主函数调用的往返（`handle_len(handle)`，64 字节 payload），ns/次。
    pub handle_call_ns: f64,
    /// 句柄路径：1 MiB payload 的校验和（payload 留在宿主内存），µs/次。
    pub handle_1mib_checksum_us: f64,
    /// 宿主直接校验和基线（不经过 wasm），µs/次。
    pub host_1mib_checksum_us: f64,
    /// 跨边界路径：宿主写入 1 MiB 到线性内存，µs/次。
    pub write_1mib_us: f64,
    /// 跨边界路径：wasm 内校验 1 MiB 线性内存，µs/次。
    pub mem_1mib_checksum_us: f64,
    /// epoch interruption：无界循环被中断的耗时（tick=5ms，deadline=2 ticks），ms。
    pub epoch_interrupt_ms: f64,
    /// 中断 trap 的类型。
    pub epoch_trap_kind: String,
    /// fuel：无界循环耗尽 5,000,000 fuel 的耗时，µs。
    pub fuel_trap_us: f64,
    /// fuel 耗尽 trap 的类型。
    pub fuel_trap_kind: String,
    /// 默认栈下能成功返回的最大递归深度（测试点）。
    pub recurse_ok_depth: u32,
    /// 默认栈下触发栈溢出的最小测试深度。
    pub recurse_fail_depth: u32,
    /// 栈溢出 trap 的类型。
    pub recurse_fail_kind: String,
    /// 配置 `max_wasm_stack = 64 KiB` 后 `recurse(50_000)` 的 trap 类型。
    pub recurse_limited_kind: String,
    /// 重建实例耗时（`Linker::instantiate`），µs/次。
    pub instance_rebuild_us: f64,
    /// `unreachable` trap 后同一实例是否还能继续调用。
    pub trap_after_call_works: bool,
    /// 内存上限 2 页、初始 1 页：`grow(1)` 的结果（应为 1，即旧页数）。
    pub grow_first_result: i32,
    /// 再 `grow(1)` 的结果（应为 -1，被配额拒绝）。
    pub grow_limit_result: i32,
    /// 越界读 trap 的类型。
    pub oob_trap_kind: String,
}

/// 运行全部基准；任何非预期错误直接返回（trap 属于预期结果，被单独捕获）。
pub fn run() -> Result<BenchReport, ProbeError> {
    // 1) 空调用往返。
    let mut probe = Probe::new(ProbeConfig::default())?;
    let mut sink: i32 = 0;
    for _ in 0..1_000 {
        sink = sink.wrapping_add(probe.add(1, 2)?);
    }
    let calls = 200_000usize;
    let started = Instant::now();
    for _ in 0..calls {
        sink = sink.wrapping_add(probe.add(1, 2)?);
    }
    let add_roundtrip_ns = started.elapsed().as_secs_f64() * 1e9 / calls as f64;

    // 2) 带宿主函数调用（句柄）的往返。
    let handle = probe.load_payload(sample_payload(64));
    for _ in 0..1_000 {
        sink = sink.wrapping_add(probe.handle_len(handle)?);
    }
    let calls = 100_000usize;
    let started = Instant::now();
    for _ in 0..calls {
        sink = sink.wrapping_add(probe.handle_len(handle)?);
    }
    let handle_call_ns = started.elapsed().as_secs_f64() * 1e9 / calls as f64;

    // 3) 1 MiB payload：句柄路径 vs 跨边界拷贝路径。
    let payload = sample_payload(1024 * 1024);
    let handle = probe.load_payload(payload.clone());
    let expected = Probe::host_checksum(&payload);
    assert_eq!(probe.handle_checksum(handle)?, expected);
    let rounds = 30usize;
    let mut total = 0.0;
    for _ in 0..rounds {
        let started = Instant::now();
        let sum = probe.handle_checksum(black_box(handle))?;
        total += started.elapsed().as_secs_f64();
        sink = sink.wrapping_add(sum);
    }
    let handle_1mib_checksum_us = total / rounds as f64 * 1e6;

    let mut total = 0.0;
    for _ in 0..rounds {
        let started = Instant::now();
        let sum = black_box(Probe::host_checksum(black_box(&payload)));
        total += started.elapsed().as_secs_f64();
        sink = sink.wrapping_add(sum);
    }
    let host_1mib_checksum_us = total / rounds as f64 * 1e6;

    let rounds = 15usize;
    let mut write_total = 0.0;
    let mut mem_total = 0.0;
    for _ in 0..rounds {
        let started = Instant::now();
        probe.write_payload_to_memory(black_box(&payload))?;
        write_total += started.elapsed().as_secs_f64();
        let started = Instant::now();
        let sum = probe.mem_checksum(black_box(payload.len() as u32))?;
        mem_total += started.elapsed().as_secs_f64();
        sink = sink.wrapping_add(sum);
        assert_eq!(sum, expected);
    }
    black_box(sink);
    let write_1mib_us = write_total / rounds as f64 * 1e6;
    let mem_1mib_checksum_us = mem_total / rounds as f64 * 1e6;

    // 4) epoch interruption：tick=5ms，deadline=2 ticks。
    let mut epoch_total = 0.0;
    let mut epoch_kind = String::new();
    let samples = 5usize;
    for _ in 0..samples {
        let mut probe = Probe::new(ProbeConfig {
            epoch_interruption: true,
            epoch_tick_ms: 5,
            ..ProbeConfig::default()
        })?;
        probe.set_epoch_deadline(2);
        let started = Instant::now();
        let error = probe.spin().expect_err("spin 应在 epoch deadline 处被中断");
        epoch_total += started.elapsed().as_secs_f64();
        epoch_kind = error.kind;
        // 中断后重置 deadline，实例仍可继续使用。
        probe.set_epoch_deadline(1_000_000);
        assert_eq!(probe.add(1, 2)?, 3);
    }
    let epoch_interrupt_ms = epoch_total / samples as f64 * 1e3;

    // 5) fuel：5,000,000 单位。
    let mut fuel_total = 0.0;
    let mut fuel_kind = String::new();
    for _ in 0..samples {
        let mut probe = Probe::new(ProbeConfig {
            consume_fuel: true,
            ..ProbeConfig::default()
        })?;
        probe.set_fuel(5_000_000)?;
        let started = Instant::now();
        let error = probe.spin().expect_err("spin 应耗尽 fuel");
        fuel_total += started.elapsed().as_secs_f64();
        fuel_kind = error.kind;
        probe.set_fuel(100_000)?;
        assert_eq!(probe.add(1, 2)?, 3);
    }
    let fuel_trap_us = fuel_total / samples as f64 * 1e6;

    // 6) 递归深度：默认栈 vs 显式 64 KiB 栈。
    let mut probe = Probe::new(ProbeConfig::default())?;
    let depths = [
        1_000u32, 10_000, 100_000, 500_000, 1_000_000, 2_000_000, 5_000_000,
    ];
    let mut recurse_ok_depth = 0u32;
    let mut recurse_fail_depth = 0u32;
    let mut recurse_fail_kind = String::new();
    for depth in depths {
        match probe.recurse(depth) {
            Ok(0) => recurse_ok_depth = depth,
            Ok(other) => panic!("recurse 返回值异常：{other}"),
            Err(error) => {
                recurse_fail_depth = depth;
                recurse_fail_kind = error.kind;
                break;
            }
        }
    }
    let mut limited = Probe::new(ProbeConfig {
        max_wasm_stack: Some(64 * 1024),
        ..ProbeConfig::default()
    })?;
    let recurse_limited_kind = match limited.recurse(50_000) {
        Ok(_) => "Ok（未触发栈限制）".to_owned(),
        Err(error) => error.kind,
    };

    // 7) 实例重建（trap 后恢复路径）。
    let mut probe = Probe::new(ProbeConfig::default())?;
    probe.rebuild()?;
    probe.rebuild()?;
    let rounds = 50usize;
    let mut total = 0.0;
    for _ in 0..rounds {
        let started = Instant::now();
        probe.rebuild()?;
        total += started.elapsed().as_secs_f64();
    }
    let instance_rebuild_us = total / rounds as f64 * 1e6;

    // 8) `unreachable` trap 后同实例是否可继续调用。
    let trap_error = probe.trap().expect_err("trap 应触发");
    assert!(trap_error.is_trap());
    let trap_after_call_works = probe.add(1, 2).map(|value| value == 3).unwrap_or(false);

    // 9) 内存上限：初始 16 页（1 MiB）、上限 17 页；再越界读。
    let initial_pages = 16;
    let mut limited = Probe::new(ProbeConfig {
        memory_limit_bytes: Some((initial_pages + 1) * 65536),
        ..ProbeConfig::default()
    })?;
    let grow_first_result = limited.grow(1)?;
    let grow_limit_result = limited.grow(1)?;
    let oob_trap_kind = limited
        .read_byte(1_200_000)
        .expect_err("越界读应 trap")
        .kind;

    Ok(BenchReport {
        add_roundtrip_ns,
        handle_call_ns,
        handle_1mib_checksum_us,
        host_1mib_checksum_us,
        write_1mib_us,
        mem_1mib_checksum_us,
        epoch_interrupt_ms,
        epoch_trap_kind: epoch_kind,
        fuel_trap_us,
        fuel_trap_kind: fuel_kind,
        recurse_ok_depth,
        recurse_fail_depth,
        recurse_fail_kind,
        recurse_limited_kind,
        instance_rebuild_us,
        trap_after_call_works,
        grow_first_result,
        grow_limit_result,
        oob_trap_kind,
    })
}
