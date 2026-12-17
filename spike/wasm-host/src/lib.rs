//! S0 第 3 条线探针：wasmtime 沙箱可行性、配额、trap 恢复与大 payload 边界成本。
//!
//! 对应设计文档 S0 第 3 条线问题：
//! - 事件回调往返开销与跨边界拷贝成本；
//! - 内存上限、CPU 时间上限（fuel / epoch interruption）、调用深度、句柄数能否强制；
//! - trap 后重建实例还是禁用插件；
//! - 大 payload 用句柄（宿主内存表）还是跨 WASM 线性内存边界。
//!
//! 结论与实测数字见 `REPORT.md`。本 crate 独立于主工作区（`spike/` 在 workspace exclude 中），
//! 仅用于选型验证，不是产品代码。

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use wasmtime::{
    Caller, Config, Engine, Instance, Linker, Module, Store, StoreLimits, StoreLimitsBuilder, Trap,
    TypedFunc,
};

pub mod bench;

/// 探针模块（WAT）：覆盖调用往返、无界循环、递归深度、显式 trap、内存增长/越界、
/// 句柄访问（宿主内存表）与线性内存校验和（跨边界拷贝）。
pub const PROBE_WAT: &str = r#"
(module
  (import "host" "payload_len" (func $payload_len (param i64) (result i32)))
  (import "host" "payload_checksum" (func $payload_checksum (param i64) (result i32)))
  (memory (export "memory") 16)
  (func (export "add") (param i32 i32) (result i32)
    local.get 0
    local.get 1
    i32.add)
  (func (export "spin")
    (loop $l
      br $l))
  (func $rec (export "recurse") (param i32) (result i32)
    local.get 0
    i32.eqz
    if (result i32)
      i32.const 0
    else
      local.get 0
      i32.const 1
      i32.sub
      call $rec
    end)
  (func (export "trap")
    unreachable)
  (func (export "grow") (param i32) (result i32)
    local.get 0
    memory.grow)
  (func (export "read_byte") (param i32) (result i32)
    local.get 0
    i32.load8_u)
  (func (export "handle_len") (param i64) (result i32)
    local.get 0
    call $payload_len)
  (func (export "handle_checksum") (param i64) (result i32)
    local.get 0
    call $payload_checksum)
  (func (export "mem_checksum") (param i32) (result i32)
    (local $i i32)
    (local $sum i32)
    (block $done
      (loop $loop
        local.get $i
        local.get 0
        i32.ge_s
        br_if $done
        local.get $sum
        local.get $i
        i32.load8_u
        i32.add
        local.set $sum
        local.get $i
        i32.const 1
        i32.add
        local.set $i
        br $loop))
    local.get $sum)
)
"#;

/// 探针错误：`kind` 为 wasmtime trap 的 Debug 名（如 `Interrupt`、`OutOfFuel`、`StackOverflow`），
/// 非 trap 错误为 `Error`；`message` 为原始错误文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeError {
    pub kind: String,
    pub message: String,
}

impl ProbeError {
    fn other(message: impl Into<String>) -> Self {
        Self {
            kind: "Error".to_owned(),
            message: message.into(),
        }
    }

    fn from_wasmtime(error: wasmtime::Error) -> Self {
        let kind = error
            .downcast_ref::<Trap>()
            .map(|trap| format!("{trap:?}"))
            .unwrap_or_else(|| "Error".to_owned());
        Self {
            kind,
            message: error.to_string(),
        }
    }

    pub fn is_trap(&self) -> bool {
        self.kind != "Error"
    }
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.kind, self.message)
    }
}

impl std::error::Error for ProbeError {}

/// 探针配置（每个 Probe 一个 Store）。
#[derive(Debug, Clone)]
pub struct ProbeConfig {
    /// 线性内存上限（字节）；`None` 表示不设限（由 wasm 默认 4GiB 上限约束）。
    pub memory_limit_bytes: Option<usize>,
    /// 启用 epoch interruption（需要配合 ticker 线程与 `set_epoch_deadline`）。
    pub epoch_interruption: bool,
    /// ticker 推进 epoch 的周期（毫秒）。
    pub epoch_tick_ms: u64,
    /// 启用 fuel 计量（需要配合 `set_fuel`）。
    pub consume_fuel: bool,
    /// wasm 栈上限（字节）；`None` 使用 wasmtime 默认值。
    pub max_wasm_stack: Option<usize>,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            memory_limit_bytes: None,
            epoch_interruption: false,
            epoch_tick_ms: 5,
            consume_fuel: false,
            max_wasm_stack: None,
        }
    }
}

/// 宿主状态：大 payload 句柄表（索引即句柄）+ 内存/表配额限制器。
pub struct HostState {
    payloads: Vec<Vec<u8>>,
    limits: StoreLimits,
}

impl HostState {
    fn receipt(&self, handle: u64) -> Option<&[u8]> {
        self.payloads.get(handle as usize).map(Vec::as_slice)
    }
}

fn checksum_bytes(bytes: &[u8]) -> i32 {
    let mut sum: u32 = 0;
    for byte in bytes {
        sum = sum.wrapping_add(u32::from(*byte));
    }
    sum as i32
}

/// 后台 epoch ticker：按周期 `increment_epoch`；Drop 时停止并回收线程。
struct EpochTicker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl EpochTicker {
    fn start(engine: Engine, tick_ms: u64) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(tick_ms.max(1)));
                engine.increment_epoch();
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for EpochTicker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 一个 wasmtime 沙箱探针：引擎 + Store + 探针模块实例。
pub struct Probe {
    #[allow(dead_code)]
    engine: Engine,
    store: Store<HostState>,
    module: Module,
    linker: Linker<HostState>,
    instance: Instance,
    /// 仅用于保活 ticker 线程（Drop 时停止）；实际推进 epoch 由后台线程完成。
    #[allow(dead_code)]
    epoch_ticker: Option<EpochTicker>,
}

impl Probe {
    pub fn new(config: ProbeConfig) -> Result<Self, ProbeError> {
        let mut wasm_config = Config::new();
        wasm_config.epoch_interruption(config.epoch_interruption);
        wasm_config.consume_fuel(config.consume_fuel);
        if let Some(bytes) = config.max_wasm_stack {
            wasm_config.max_wasm_stack(bytes);
        }
        let engine = Engine::new(&wasm_config).map_err(ProbeError::from_wasmtime)?;

        let mut limits_builder = StoreLimitsBuilder::new();
        if let Some(bytes) = config.memory_limit_bytes {
            limits_builder = limits_builder.memory_size(bytes);
        }
        let state = HostState {
            payloads: Vec::new(),
            limits: limits_builder.build(),
        };
        let mut store = Store::new(&engine, state);
        store.limiter(|state| &mut state.limits);

        let module = Module::new(&engine, PROBE_WAT).map_err(ProbeError::from_wasmtime)?;
        let mut linker: Linker<HostState> = Linker::new(&engine);
        linker
            .func_wrap(
                "host",
                "payload_len",
                |caller: Caller<'_, HostState>, handle: u64| -> i32 {
                    caller
                        .data()
                        .receipt(handle)
                        .map(|bytes| bytes.len() as i32)
                        .unwrap_or(-1)
                },
            )
            .map_err(ProbeError::from_wasmtime)?;
        linker
            .func_wrap(
                "host",
                "payload_checksum",
                |caller: Caller<'_, HostState>, handle: u64| -> i32 {
                    caller
                        .data()
                        .receipt(handle)
                        .map(checksum_bytes)
                        .unwrap_or(-1)
                },
            )
            .map_err(ProbeError::from_wasmtime)?;
        let instance = linker
            .instantiate(&mut store, &module)
            .map_err(ProbeError::from_wasmtime)?;
        let epoch_ticker = if config.epoch_interruption {
            Some(EpochTicker::start(engine.clone(), config.epoch_tick_ms))
        } else {
            None
        };
        Ok(Self {
            engine,
            store,
            module,
            linker,
            instance,
            epoch_ticker,
        })
    }

    fn typed<Params, Results>(
        &mut self,
        name: &str,
    ) -> Result<TypedFunc<Params, Results>, ProbeError>
    where
        Params: wasmtime::WasmParams,
        Results: wasmtime::WasmResults,
    {
        self.instance
            .get_typed_func(&mut self.store, name)
            .map_err(ProbeError::from_wasmtime)
    }

    /// `add(a, b)`：最小调用往返。
    pub fn add(&mut self, a: i32, b: i32) -> Result<i32, ProbeError> {
        let func: TypedFunc<(i32, i32), i32> = self.typed("add")?;
        func.call(&mut self.store, (a, b))
            .map_err(ProbeError::from_wasmtime)
    }

    /// 无界循环（必须配合 fuel 或 epoch deadline，否则会卡住）。
    pub fn spin(&mut self) -> Result<(), ProbeError> {
        let func: TypedFunc<(), ()> = self.typed("spin")?;
        func.call(&mut self.store, ())
            .map_err(ProbeError::from_wasmtime)
    }

    /// 递归 `depth` 层；用于观测栈上限 / 调用深度。
    pub fn recurse(&mut self, depth: u32) -> Result<i32, ProbeError> {
        let func: TypedFunc<i32, i32> = self.typed("recurse")?;
        func.call(&mut self.store, depth as i32)
            .map_err(ProbeError::from_wasmtime)
    }

    /// 触发 `unreachable` trap。
    pub fn trap(&mut self) -> Result<(), ProbeError> {
        let func: TypedFunc<(), ()> = self.typed("trap")?;
        func.call(&mut self.store, ())
            .map_err(ProbeError::from_wasmtime)
    }

    /// 尝试把线性内存增长 `pages` 页；被配额拒绝时返回 `-1`。
    pub fn grow(&mut self, pages: i32) -> Result<i32, ProbeError> {
        let func: TypedFunc<i32, i32> = self.typed("grow")?;
        func.call(&mut self.store, pages)
            .map_err(ProbeError::from_wasmtime)
    }

    /// 读取线性内存某字节；越界触发 trap。
    pub fn read_byte(&mut self, offset: i32) -> Result<i32, ProbeError> {
        let func: TypedFunc<i32, i32> = self.typed("read_byte")?;
        func.call(&mut self.store, offset)
            .map_err(ProbeError::from_wasmtime)
    }

    /// 把一份 payload 放进宿主内存表，返回句柄（索引）。
    pub fn load_payload(&mut self, payload: Vec<u8>) -> u64 {
        let state = self.store.data_mut();
        let handle = state.payloads.len() as u64;
        state.payloads.push(payload);
        handle
    }

    /// 经宿主函数读取句柄长度（不跨边界拷贝 payload）。
    pub fn handle_len(&mut self, handle: u64) -> Result<i32, ProbeError> {
        let func: TypedFunc<u64, i32> = self.typed("handle_len")?;
        func.call(&mut self.store, handle)
            .map_err(ProbeError::from_wasmtime)
    }

    /// 经宿主函数计算句柄 payload 的校验和（payload 留在宿主内存）。
    pub fn handle_checksum(&mut self, handle: u64) -> Result<i32, ProbeError> {
        let func: TypedFunc<u64, i32> = self.typed("handle_checksum")?;
        func.call(&mut self.store, handle)
            .map_err(ProbeError::from_wasmtime)
    }

    /// 把 payload 写入 WASM 线性内存起始处（跨边界拷贝路径）。
    pub fn write_payload_to_memory(&mut self, payload: &[u8]) -> Result<(), ProbeError> {
        let memory = self
            .instance
            .get_memory(&mut self.store, "memory")
            .ok_or_else(|| ProbeError::other("memory export missing"))?;
        let data = memory.data_mut(&mut self.store);
        if payload.len() > data.len() {
            return Err(ProbeError::other(format!(
                "payload {} bytes exceeds linear memory {} bytes",
                payload.len(),
                data.len()
            )));
        }
        data[..payload.len()].copy_from_slice(payload);
        Ok(())
    }

    /// 在 WASM 内计算线性内存前 `len` 字节的校验和。
    pub fn mem_checksum(&mut self, len: u32) -> Result<i32, ProbeError> {
        let func: TypedFunc<i32, i32> = self.typed("mem_checksum")?;
        func.call(&mut self.store, len as i32)
            .map_err(ProbeError::from_wasmtime)
    }

    /// 重置 fuel（`consume_fuel` 模式）。
    pub fn set_fuel(&mut self, fuel: u64) -> Result<(), ProbeError> {
        self.store.set_fuel(fuel).map_err(ProbeError::from_wasmtime)
    }

    /// 设置 epoch deadline（相对当前 epoch 的 tick 数）。
    pub fn set_epoch_deadline(&mut self, ticks: u64) {
        self.store.set_epoch_deadline(ticks);
    }

    /// 重建实例（trap/超限后的恢复路径）；保留 Store 与宿主状态。
    pub fn rebuild(&mut self) -> Result<(), ProbeError> {
        let instance = self
            .linker
            .instantiate(&mut self.store, &self.module)
            .map_err(ProbeError::from_wasmtime)?;
        self.instance = instance;
        Ok(())
    }

    /// 当前线性内存字节数。
    pub fn memory_size_bytes(&mut self) -> usize {
        self.instance
            .get_memory(&mut self.store, "memory")
            .map(|memory| memory.data(&self.store).len())
            .unwrap_or(0)
    }

    /// 宿主侧直接计算校验和（用于与跨边界路径对比）。
    pub fn host_checksum(payload: &[u8]) -> i32 {
        checksum_bytes(payload)
    }
}

/// 测试用 payload：长度 `len`，字节按 `i % 251` 生成。
pub fn sample_payload(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}
