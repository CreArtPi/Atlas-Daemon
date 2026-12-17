# S0 第 3 条线探针报告：wasmtime 沙箱可行性

- 日期：2026-12-16
- 环境：Windows（PowerShell）、rustc 1.98.0、wasmtime **51.0.1**（`default-features = false`，features = `cranelift`/`runtime`/`std`/`wat`）、release 构建
- 探针：`spike/wasm-host`（独立 workspace；`cargo test` 8 个测试；`cargo run --release` 输出以下数字）
- 对应设计文档：S0 第 3 条线问题、FR-PLG-07/09/15/16、性能表（事件分发与跨边界开销）

> 数字为单机单线程实测（release；debug 下调用往返约 3.8 µs、1 MiB 宿主计算约 2.3 ms，仅用于量级对比）。
> 首次 release 构建约 1m46s（编译 cranelift/wasmtime），增量构建约 2s。所有依赖可从 rsproxy 镜像获取。

## 实测结果（release）

| 项目 | 结果 |
|-|-|
| 空调用往返（`add(1, 2)`） | **213 ns/次** |
| 带宿主函数调用往返（`handle_len(handle)`） | **212 ns/次** |
| 1 MiB payload 校验和（句柄路径，payload 留在宿主内存） | **59.1 µs/次**（宿主直接计算基线 62.3 µs/次） |
| 1 MiB payload 跨边界：宿主写入线性内存 | **31.8 µs/次** |
| 1 MiB payload 跨边界：wasm 内逐字节校验 | **310.1 µs/次**（字节循环；合计 341.9 µs/次） |
| epoch interruption（tick=5 ms，deadline=2）中断无界循环 | **11.0 ms**，trap `Interrupt` |
| fuel 耗尽（5,000,000 单位）无界循环 | **874.4 µs**，trap `OutOfFuel` |
| 递归深度（默认栈） | 10,000 层成功；100,000 层 trap `StackOverflow` |
| 递归深度（`max_wasm_stack = 64 KiB`） | `recurse(50_000)` trap `StackOverflow` |
| `unreachable` trap 后同实例继续调用 | **可继续调用**（`add(1, 2) == 3`） |
| `Linker::instantiate` 重建实例 | **4.1 µs/次** |
| 内存上限（初始 16 页、上限 17 页） | `grow(1)` → 16（允许）；再 `grow(1)` → **-1**（配额拒绝，不 trap） |
| 越界读（超出 17 页） | trap `MemoryOutOfBounds` |

## 对 S0 第 3 条线问题的回答

### 1. 事件回调往返开销与跨边界拷贝成本

- 一次 wasm 调用（含 `TypedFunc` 动态分发）约 **210 ns**；带一个宿主函数调用同样约 212 ns（宿主函数本身开销可忽略）。即使每个事件触发一次插件回调，10k 事件/s 也仅约 2 ms/s CPU，**不拖慢主循环**（FR-PLG-06 的可行性基础）。
- 1 MiB 数据从宿主写入 WASM 线性内存约 **32 µs**（≈ 33 GB/s memcpy）；若插件再在 wasm 内逐字节扫描则另加 ~310 µs（取决于插件算法）。同一 payload 走句柄（留在宿主内存、宿主侧计算）为 **59 µs**，与宿主直接计算（62 µs）基本一致——**句柄路径的额外成本只有一次 ~210 ns 的调用**。
- 结论：**大 payload 必须走句柄**（FR-PLG-09）：句柄 = 宿主内存表索引（`u64`），WASM 侧只传句柄；小 payload（几十到几百字节）可直接传值/线性内存，成本可接受。建议阈值：≥ 8–16 KiB 走句柄，小对象内联。

### 2. 内存上限、CPU 时间上限、调用深度、句柄数能否强制

| 配额 | 手段 | 实测/结论 |
|-|-|-|
| 内存上限 | `StoreLimitsBuilder::memory_size(bytes)` + `Store::limiter`；表上限 `table_elements` | 可强制：超限时 `memory.grow` 返回 -1（wasm 语义，不 trap）；越界访问 trap `MemoryOutOfBounds`。**插件必须在 grow 失败时自行降级，宿主据此判定超限并记录**；可在调用前后检查实际内存用量 |
| CPU 时间上限 | **fuel**（`Config::consume_fuel` + `Store::set_fuel`）或 **epoch interruption**（`Config::epoch_interruption` + `set_epoch_deadline` + ticker `increment_epoch`） | 均可强制 trap：fuel → `OutOfFuel`（5M 单位 ≈ 0.87 ms，确定性指令计数，适合"单次调用 CPU 预算"）；epoch → `Interrupt`（tick=5 ms、deadline=2 → 11.0 ms，墙钟近似，ticker 开销可忽略，适合"周期看门狗"）。**建议两者都配**：fuel 作单次调用硬预算，epoch 作卡死兜底 |
| 调用深度 | `Config::max_wasm_stack(bytes)`（栈预算）+ wasm 内递归自然栈溢出 trap；精确"帧数"需 call hook（wasmtime 提供 `call-hook` feature） | 可强制：默认栈 10k 成功 / 100k `StackOverflow`；64 KiB 栈下 50k 即 trap。**按帧数计深度**未启用 `call-hook` 探针，建议 M1 用栈上限 + 调用前深度计数（宿主函数入口计数）近似 |
| 句柄数 | 宿主句柄表容量（`Vec` 上限；超限返回错误/约定值） | 可强制：句柄即宿主表索引，容量由宿主控制；无效句柄已按约定返回 -1（不 panic）。耗尽的处理由宿主实现（拒绝分配并记录） |
| 并发实例数 | 每个插件一个 `Store`+`Instance`；宿主按插件计数限制并发调用（同步锁） | 结构上可强制（1 实例/插件；并发调用数上限由宿主锁/队列控制）；本探针未压测多实例并发开销 |

### 3. trap 后重建实例还是禁用插件

- `unreachable` trap 后**同一实例仍可继续调用**（wasmtime 在 trap 后回退到宿主栈，实例状态未破坏）；重建实例仅 **4.1 µs/次**，且保留 `Store` 与宿主状态（句柄表在 `Store` 中存活，重建后仍可读旧 payload；新实例线性内存重置为初始大小/零值）。
- 因此建议策略（喂 FR-PLG-15/FR-PLG-07）：
  1. 任何 trap/超限先**记录**（插件、事件/调用、trap 类型、时间）并**重建实例**（成本可忽略），按退避重试；
  2. 同一插件在时间窗内超限/panic 次数超过阈值 → **禁用插件**并上报模块（`notify`/审计），保留可查询的失败记录；
  3. 重建后需重新初始化插件内存态（线性内存清零、静态数据重新实例化；宿主状态保留）——插件应通过 `on_load`/事件重新建立自身状态；
  4. fuel 耗尽后需宿主重新 `set_fuel`；epoch 中断后需重新 `set_epoch_deadline`（实测：不重置时后续调用会立即 `Interrupt`）。

### 4. 大 payload：句柄还是共享内存

- 句柄（宿主内存表 + 索引）已实测可行且开销最低（额外 ~0.2 µs），不需要 WASM 共享内存；wasmtime 共享内存（threads 特性）本探针未启用。
- 跨边界拷贝的 32 µs/MiB 只在确实需要把数据交给 WASM 内算法时付出；事件、日志、配置等以宿主为中心的数据一律走句柄。
- 该结论直接支持 FR-PLG-09「不得让大 payload 穿过 WASM 线性内存边界，必须使用句柄或共享内存」。

## 构建与 API 备注（供 M1 实现参考）

- 最小特性集 `cranelift,runtime,std,wat` 可完成 JIT、`Linker::func_wrap` 宿主函数、`StoreLimits`、fuel、epoch interruption、`Config::max_wasm_stack`、`Trap::downcast_ref`。
- 未启用：component model、WASI、async、threads、pooling allocator、parallel compilation、cache、profiling。
- `TypedFunc` 调用前按名称 `get_typed_func`（每调用查找一次，已包含在 210 ns 内；M1 可缓存 `TypedFunc` 进一步降低）。
- `Linker::instantiate` 每次重建约 4 µs（未启用 pooling allocator；若重建频繁可评估 pooling）。
- 尚未验证：Rust 插件编译到 `wasm32-unknown-unknown`/`wasm32-wasip1` 的实际产物与体积（下一增量：把 `StubRuntime` 替换为 wasmtime 宿主时验证）；`call-hook` 精确调用深度；多实例并发；长时间运行内存碎片；跨平台（Linux/macOS）行为。
- 对 FR-PLG-16（签名）的输入：本探针不涉及签名；`.atlas` 容器已有 `manifest + payload` 布局，可直接追加签名字段（下下一增量）。

## 结论

- **wasmtime 51.0.1 可作为原生插件沙箱**：JIT 可用、最小特性集可编译（首次 release 构建 ~1m46s）、事件回调往返 ~0.2 µs、句柄路径零拷贝开销、5 类配额（内存/fuel/epoch/栈/句柄）均可强制或结构上可强制、trap 后重建成本 ~4 µs。
- S0 第 3 条线问题均有可执行结论，可直接驱动 M1：`atlas-plugin` 的 `StubRuntime` 替换为 wasmtime 宿主（`PluginRuntime` 接口已按此设计），大 payload 走句柄表，配额以 fuel + epoch + StoreLimits + max_wasm_stack 组合实现，trap 后记录并重建实例、超阈禁用。

## 复现

```powershell
cargo test --manifest-path spike/wasm-host/Cargo.toml
cargo run --release --manifest-path spike/wasm-host/Cargo.toml
```
