//! S0 第 3 条线探针测试：验证 wasmtime 沙箱的配额强制、trap 恢复与大 payload 边界路径。

use std::time::{Duration, Instant};

use atlas_s0_wasm_host::{sample_payload, Probe, ProbeConfig};

fn default_probe() -> Probe {
    Probe::new(ProbeConfig::default()).expect("create default probe")
}

#[test]
fn add_handle_and_memory_paths_agree() {
    let mut probe = default_probe();
    assert_eq!(probe.add(2, 3).unwrap(), 5);
    assert_eq!(probe.add(-1, 1).unwrap(), 0);

    // 句柄路径：payload 留在宿主内存，guest 经宿主函数读取长度/校验和。
    let payload = sample_payload(1_000);
    let expected = Probe::host_checksum(&payload);
    let handle = probe.load_payload(payload.clone());
    assert_eq!(handle, 0);
    assert_eq!(probe.handle_len(handle).unwrap(), 1_000);
    assert_eq!(probe.handle_checksum(handle).unwrap(), expected);
    // 无效句柄返回 -1（由宿主函数约定，不 panic）。
    assert_eq!(probe.handle_len(7).unwrap(), -1);
    assert_eq!(probe.handle_checksum(7).unwrap(), -1);

    // 跨边界路径：写入线性内存后 guest 可读；两路径校验和一致。
    probe.write_payload_to_memory(&payload).unwrap();
    assert_eq!(probe.mem_checksum(payload.len() as u32).unwrap(), expected);
    assert_eq!(probe.read_byte(0).unwrap(), i32::from(payload[0]));
    assert_eq!(
        probe.read_byte(payload.len() as i32 - 1).unwrap(),
        i32::from(payload[payload.len() - 1])
    );
    assert_eq!(probe.memory_size_bytes(), 16 * 65536);
}

#[test]
fn handle_payload_does_not_cross_linear_memory() {
    let mut probe = default_probe();
    let payload = sample_payload(1024 * 1024);
    let expected = Probe::host_checksum(&payload);
    assert_ne!(expected, 0);
    let handle = probe.load_payload(payload);

    // 句柄路径正确；线性内存仍是初始零值——1 MiB payload 没有写进 WASM 线性内存。
    assert_eq!(probe.handle_checksum(handle).unwrap(), expected);
    assert_eq!(probe.mem_checksum(4096).unwrap(), 0);
}

#[test]
fn memory_limit_is_enforced_and_oob_traps() {
    let mut probe = Probe::new(ProbeConfig {
        memory_limit_bytes: Some(17 * 65536),
        ..ProbeConfig::default()
    })
    .unwrap();
    assert_eq!(probe.memory_size_bytes(), 16 * 65536);

    // grow(1)：16 页 → 17 页，返回旧页数 16，被允许。
    assert_eq!(probe.grow(1).unwrap(), 16);
    assert_eq!(probe.memory_size_bytes(), 17 * 65536);
    // 再 grow(1)：超过 17 页上限，被配额拒绝（memory.grow 返回 -1，内存保持不变）。
    assert_eq!(probe.grow(1).unwrap(), -1);
    assert_eq!(probe.memory_size_bytes(), 17 * 65536);
    // 直接越界访问：trap（不破坏实例）。
    let error = probe.read_byte(1_200_000).expect_err("越界读应 trap");
    assert!(error.is_trap(), "error={error}");
    assert!(
        error.kind.contains("MemoryOutOfBounds") || error.message.contains("out of bounds"),
        "error={error}"
    );
    assert_eq!(probe.add(1, 2).unwrap(), 3);
}

#[test]
fn fuel_quota_traps_and_recovers() {
    let mut probe = Probe::new(ProbeConfig {
        consume_fuel: true,
        ..ProbeConfig::default()
    })
    .unwrap();

    probe.set_fuel(5_000_000).unwrap();
    let started = Instant::now();
    let error = probe.spin().expect_err("无界循环应耗尽 fuel");
    let elapsed = started.elapsed();
    assert!(error.is_trap(), "error={error}");
    assert!(
        error.kind.contains("OutOfFuel") || error.message.to_lowercase().contains("fuel"),
        "error={error}"
    );
    assert!(elapsed < Duration::from_secs(5), "elapsed={elapsed:?}");

    // 重新补充 fuel 后实例可继续使用；再次耗尽仍会 trap。
    probe.set_fuel(1_000_000).unwrap();
    assert_eq!(probe.add(1, 2).unwrap(), 3);
    let error = probe.spin().expect_err("补充少量 fuel 后仍应耗尽");
    assert!(error.is_trap(), "error={error}");
    probe.set_fuel(100_000).unwrap();
    assert_eq!(probe.add(40, 2).unwrap(), 42);
}

#[test]
fn epoch_interruption_traps_unbounded_loop_and_resets() {
    let mut probe = Probe::new(ProbeConfig {
        epoch_interruption: true,
        epoch_tick_ms: 5,
        ..ProbeConfig::default()
    })
    .unwrap();

    probe.set_epoch_deadline(2);
    let started = Instant::now();
    let error = probe.spin().expect_err("无界循环应被 epoch 中断");
    let elapsed = started.elapsed();
    assert!(error.is_trap(), "error={error}");
    assert!(
        error.kind.contains("Interrupt") || error.message.to_lowercase().contains("interrupt"),
        "error={error}"
    );
    assert!(
        elapsed >= Duration::from_millis(1) && elapsed < Duration::from_secs(2),
        "elapsed={elapsed:?}"
    );

    // 中断后必须重置 deadline，实例才能继续使用（Store 与实例都保留）。
    probe.set_epoch_deadline(1_000_000);
    assert_eq!(probe.add(1, 2).unwrap(), 3);
    // 重置新 deadline 后再次触发中断。
    probe.set_epoch_deadline(2);
    let error = probe.spin().expect_err("再次设置 deadline 后仍应中断");
    assert!(error.is_trap(), "error={error}");
    probe.set_epoch_deadline(1_000_000);
    let handle = probe.load_payload(sample_payload(64));
    assert_eq!(probe.handle_len(handle).unwrap(), 64);
}

#[test]
fn call_depth_quota_traps_and_rebuild_recovers() {
    // 64 KiB 栈上限：浅递归成功，深递归栈溢出 trap。
    let mut probe = Probe::new(ProbeConfig {
        max_wasm_stack: Some(64 * 1024),
        ..ProbeConfig::default()
    })
    .unwrap();
    assert_eq!(probe.recurse(10).unwrap(), 0);
    let error = probe.recurse(100_000).expect_err("深递归应栈溢出");
    assert!(error.is_trap(), "error={error}");
    assert!(
        error.kind.contains("StackOverflow") || error.message.to_lowercase().contains("stack"),
        "error={error}"
    );

    // 栈溢出后重建实例即可恢复。
    probe.rebuild().unwrap();
    assert_eq!(probe.add(1, 2).unwrap(), 3);
    assert_eq!(probe.recurse(10).unwrap(), 0);

    // 默认栈：1000 层递归成功。
    let mut default = default_probe();
    assert_eq!(default.recurse(1_000).unwrap(), 0);
}

#[test]
fn trap_and_rebuild_keep_host_state() {
    let mut probe = default_probe();
    let payload = sample_payload(256);
    let expected = Probe::host_checksum(&payload);
    let handle = probe.load_payload(payload.clone());

    // unreachable trap：同实例可继续调用。
    let error = probe.trap().expect_err("unreachable 应 trap");
    assert!(error.is_trap(), "error={error}");
    assert!(
        error.kind.contains("Unreachable") || error.message.contains("unreachable"),
        "error={error}"
    );
    assert_eq!(probe.add(1, 2).unwrap(), 3);

    // 重建实例：Store 与宿主句柄表保留，新实例可继续通过句柄读取原 payload。
    probe.rebuild().unwrap();
    assert_eq!(probe.add(40, 2).unwrap(), 42);
    assert_eq!(probe.handle_len(handle).unwrap(), 256);
    assert_eq!(probe.handle_checksum(handle).unwrap(), expected);
    // 新实例的线性内存是全新的（初始 16 页零值）。
    assert_eq!(probe.memory_size_bytes(), 16 * 65536);
    probe.write_payload_to_memory(&payload).unwrap();
    assert_eq!(probe.mem_checksum(256).unwrap(), expected);
    assert_eq!(probe.read_byte(0).unwrap(), i32::from(payload[0]));
}

#[test]
fn probe_error_display_and_trap_flag() {
    let mut probe = default_probe();
    let error = probe.trap().unwrap_err();
    assert!(error.is_trap());
    let text = error.to_string();
    assert!(text.starts_with('['), "text={text}");
    // 非 trap 错误（例如 payload 超过内存）标记为非 trap。
    let error = probe
        .write_payload_to_memory(&vec![0u8; 2 * 1024 * 1024])
        .unwrap_err();
    assert!(!error.is_trap(), "error={error}");
    assert_eq!(error.kind, "Error");
}
