# S0 第 3 条线探针：wasmtime 沙箱（`spike/wasm-host`）

独立于主工作区的探针 crate（`spike/` 在根 workspace `exclude` 中），验证 wasmtime 作为原生插件沙箱的：

- 事件回调往返开销与跨边界拷贝成本；
- 内存上限、CPU 时间上限（fuel / epoch interruption）、调用深度、句柄数的强制手段；
- trap 后同实例恢复 / 重建实例 / 禁用插件的策略依据；
- 大 payload 走句柄（宿主内存表）还是跨线性内存边界。

## 用法

```powershell
cargo test --manifest-path spike/wasm-host/Cargo.toml
cargo run --release --manifest-path spike/wasm-host/Cargo.toml
```

- 依赖：`wasmtime 51.0.1`（`default-features = false`，features = `cranelift`/`runtime`/`std`/`wat`）；首次 release 构建约 1m46s。
- 测试（8 个）：`tests/sandbox.rs`——调用/句柄/内存路径一致、句柄 payload 不跨线性内存、内存上限与越界 trap、fuel 配额与恢复、epoch 中断与 deadline 重置、调用深度配额与重建、trap 后重建保留宿主状态、错误展示。
- 基准数字与结论：见 `REPORT.md`。
