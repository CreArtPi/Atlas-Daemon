//! 插件宿主生命周期：发现、加载/卸载/重载/启用/禁用、依赖顺序、失败记录（FR-PLG-02/04/05/06/07/11/12 的宿主侧）。
//!
//! - 插件来源：`plugin_directories` 下的 `*.atlas`（启用）/`*.atlas.disabled`（禁用）单文件，以及
//!   含 `manifest.yml` 的开发形态目录（`<name>.disabled` 为禁用态）；其他文件/目录（如 Python 插件）忽略；
//! - 执行器由 [`PluginRuntime`] 注入：测试用替身，CLI 当前用 [`StubRuntime`]（只登记组件、不执行 WASM，
//!   真正的 wasmtime 宿主待 S0 第 3 条线）；宿主负责生命周期与依赖不变量；
//! - 不变量：任何已加载插件的依赖都必须已加载且版本满足。`unload`/`disable` 在存在已加载依赖者时拒绝；
//!   `reload` 会按依赖闭包先卸载再按顺序重载；`reloadall`/`reload`（`reload plugin`）对启用集合做对账；
//! - 失败（发现/manifest/依赖/执行器/事件回调）记入 [`PluginHost::failures`]（可查询），不静默吞掉；
//! - 事件分发 `dispatch_event` 逐个调用已加载插件，单个插件失败只记录并继续（FR-PLG-06/07 的宿主边界）；
//! - 禁用/启用通过文件重命名实现（`.atlas` ↔ `.atlas.disabled`，目录 `<name>` ↔ `<name>.disabled`）。

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;

use atlas_core::event::Event;
use atlas_core::permission::{PermissionFile, PermissionLevel};
use atlas_core::plugin::{PluginCommandInfo, PluginControl, PluginControlOutcome};

use crate::command_args::{self, ArgSpec};
use crate::manifest::{PluginError, PluginManifest, MANIFEST_FILE_NAME};
use crate::package::AtlasPackage;
use crate::resolve::resolve_load_order;
use crate::signature::{self, SignaturePolicy, TrustStore};

/// 插件执行器接口（WASM 宿主、Python 兼容层或测试替身；宿主不关心实现形态，FR-HOST-01）。
///
/// 要求 `Send`：宿主可经 `SharedPluginHost`（互斥锁）在控制循环与事件总线监听器之间共享。
pub trait PluginRuntime: Send {
    /// 加载一个插件实例（manifest + 组件字节）。
    fn load(&mut self, manifest: &PluginManifest, component: &[u8]) -> Result<(), PluginError>;
    /// 卸载一个插件实例。
    fn unload(&mut self, plugin_id: &str) -> Result<(), PluginError>;
    /// 向插件分发一条事件；返回错误表示该插件回调失败（由宿主记录并隔离）。
    fn on_event(&mut self, plugin_id: &str, event: &Event) -> Result<(), PluginError>;
    /// 取走执行器收集的插件日志（`atlas.log`）；默认空实现（无日志能力的执行器可忽略）。
    fn take_logs(&mut self) -> Vec<PluginLogLine> {
        Vec::new()
    }
    /// 取走执行器报告的插件命令注册（`atlas.register_command`）；默认空实现。
    fn take_command_registrations(&mut self) -> Vec<CommandRegistration> {
        Vec::new()
    }
    /// 取走执行器报告的事件订阅快照（`atlas.subscribe`）；默认空实现（不限制，接收全部事件）。
    fn take_subscriptions(&mut self) -> Vec<SubscriptionUpdate> {
        Vec::new()
    }
    /// 取走执行器报告的插件命令参数规格（`atlas.set_command_args`）；默认空实现。
    fn take_command_args(&mut self) -> Vec<CommandArgsUpdate> {
        Vec::new()
    }
    /// 设置插件配置存储根目录（宿主的 `config/`）；插件配置落 `<root>/<plugin_id>/config.yml`。
    /// 默认忽略（无配置能力的执行器可忽略）。
    fn set_config_dir(&mut self, dir: PathBuf) {
        let _ = dir;
    }
    /// 取走执行器收集的能力违规（插件调用了 manifest 未声明的能力；FR-PLG-11）；默认空实现。
    fn take_violations(&mut self) -> Vec<CapabilityViolation> {
        Vec::new()
    }
    /// 更新插件可见的权限快照（`atlas.permission_level` 查询用）；默认忽略。
    fn set_permissions(&mut self, permissions: &PermissionFile) {
        let _ = permissions;
    }
    /// 执行一条插件命令（`atlas_on_command`）；默认表示执行器不支持插件命令。
    fn on_command(
        &mut self,
        plugin_id: &str,
        name: &str,
        args: &str,
        source_level: u8,
        source: &str,
    ) -> Result<Vec<String>, PluginError> {
        let _ = (plugin_id, name, args, source_level, source);
        Err(PluginError::Io("执行器不支持插件命令".to_owned()))
    }
}

/// 执行器报告的插件命令注册（`atlas.register_command*`；由宿主校验 manifest 权限、前缀/名称与
/// 保留命名空间后按完整触发词登记）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRegistration {
    pub plugin_id: String,
    /// 前缀（非空、无空白；如 `!!`、`@`、`@@`）。
    pub prefix: String,
    /// 命令名部分（小写 `[a-z][a-z0-9_]*`）。
    pub name: String,
    pub description: String,
    pub level: u8,
}

/// 执行器报告的事件订阅快照（`atlas.subscribe`；`patterns` 为空表示未限制）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionUpdate {
    pub plugin_id: String,
    pub patterns: Vec<String>,
}

/// 执行器报告的插件命令参数规格（`atlas.set_command_args*`；宿主按完整触发词 `prefix + name`
/// 归属校验并解析后挂到命令上）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandArgsUpdate {
    pub plugin_id: String,
    pub prefix: String,
    pub name: String,
    pub spec: String,
}

/// 执行器报告的能力违规：插件调用了 manifest 未声明的能力（FR-PLG-11）。
///
/// 调用本身返回权限拒绝码，宿主记入 `failures`（`stage="permission"`）并可经
/// `node.error@v1`（`NP.node.plugin_permission_denied`）上报。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityViolation {
    pub plugin_id: String,
    /// manifest 权限名（如 `config.read`、`config.write`）。
    pub capability: &'static str,
    /// 被拒绝的 host API 名（如 `config_get`、`config_set`）。
    pub api: &'static str,
}

/// 保留命名空间（插件命令不得使用）：
/// - `!!atlas*`：内置命名空间（含 `!!atlas`、`!!atlasfoo` 等易混淆触发词；内置只认 `!!atlas <子命令>`）；
/// - 旧根 `!!MCDR` 及其大小写变体（`!!MCDR*`、`!!mcdr*` 等）：已停用，不再有效，也不允许插件占用；
/// - 精确 `!!help`：内置帮助命令（不要求 admin）。
///
/// 其余内置顶层名（`status`、`reload`、`permission`、`plugin`、`server` 等）在 `!!` 前缀下**不再保留**：
/// 内置命令只认 `!!atlas <子命令>`，插件可用 `prefix="!!"` 注册 `!!status` 等而不与内置冲突
/// （最小破坏原则；见 docs/USAGE.md 迁移说明）。
const RESERVED_ATLAS_PREFIX: &str = "!!atlas";
/// 小写形式；与 `trigger.to_ascii_lowercase()` 比较（旧根 `!!MCDR` 不分大小写保留）。
const RESERVED_MCDR_PREFIX: &str = "!!mcdr";
const RESERVED_HELP_TRIGGER: &str = "!!help";
/// 前缀长度上限（字节；前缀至少 1 字节）。
const MAX_COMMAND_PREFIX_LEN: usize = 16;
/// 完整触发词长度上限（字节；`prefix + name`）。
const MAX_COMMAND_TRIGGER_LEN: usize = 64;

/// 订阅模式匹配：`*`、`prefix.*`、精确事件名。
fn subscription_matches(patterns: &[String], event_name: &str) -> bool {
    patterns.iter().any(|pattern| {
        if pattern == "*" {
            return true;
        }
        if let Some(prefix) = pattern.strip_suffix('*') {
            return event_name.starts_with(prefix);
        }
        pattern == event_name
    })
}

/// 校验命令名部分：1–32 字节、首字符小写字母、其余仅 `[a-z0-9_]`（不含保留字校验）。
fn validate_command_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 32 {
        return Err(format!("命令名 `{name}` 长度必须为 1–32"));
    }
    let mut bytes = name.bytes();
    let first = bytes.next().expect("non-empty");
    if !first.is_ascii_lowercase() {
        return Err(format!("命令名 `{name}` 必须以小写字母开头"));
    }
    if let Some(bad) = bytes.find(|b| !(b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_'))
    {
        return Err(format!(
            "命令名 `{name}` 含非法字符 `{}`（仅允许小写字母、数字与下划线）",
            bad as char
        ));
    }
    Ok(())
}

/// 校验前缀：1–16 字节、非空、无空白/控制字符（允许任意其它字符，如 `!!`、`@`、`@@`、`#`）。
fn validate_command_prefix(prefix: &str) -> Result<(), String> {
    if prefix.is_empty() || prefix.len() > MAX_COMMAND_PREFIX_LEN {
        return Err(format!(
            "前缀 `{prefix}` 长度必须为 1–{MAX_COMMAND_PREFIX_LEN} 字节"
        ));
    }
    if let Some(bad) = prefix
        .chars()
        .find(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(format!(
            "前缀 `{prefix}` 不得含空白或控制字符（发现 `{bad:?}`）"
        ));
    }
    Ok(())
}

/// 校验 `prefix + name` 组成的完整触发词：前缀/名称合法、长度上限、保留命名空间。
fn validate_command_identity(prefix: &str, name: &str) -> Result<(), String> {
    validate_command_prefix(prefix)?;
    validate_command_name(name)?;
    let trigger = format!("{prefix}{name}");
    if trigger.len() > MAX_COMMAND_TRIGGER_LEN {
        return Err(format!(
            "完整触发词 `{trigger}` 过长（{} 字节，上限 {MAX_COMMAND_TRIGGER_LEN}）",
            trigger.len()
        ));
    }
    if trigger.starts_with(RESERVED_ATLAS_PREFIX) {
        return Err(format!(
            "完整触发词 `{trigger}` 属于内置 `{RESERVED_ATLAS_PREFIX}` 命名空间（插件命令不得挂在 `!!atlas` 下）"
        ));
    }
    if trigger
        .to_ascii_lowercase()
        .starts_with(RESERVED_MCDR_PREFIX)
    {
        return Err(format!(
            "完整触发词 `{trigger}` 属于已停用的旧根 `!!MCDR` 保留命名空间（不分大小写）"
        ));
    }
    if trigger == RESERVED_HELP_TRIGGER {
        return Err(format!(
            "`{RESERVED_HELP_TRIGGER}` 为内置保留命令（不要求 admin），插件命令不得使用"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct PluginCommand {
    plugin_id: String,
    /// 前缀（`prefix + name` = 命令表键/完整触发词）。
    prefix: String,
    /// 命令名部分（完整触发词 = `prefix + name`）。
    name: String,
    description: String,
    level: u8,
    /// 参数规格（`atlas.set_command_args*`；`None` = 未声明，不校验参数数量/无补全）。
    spec: Option<Vec<ArgSpec>>,
}

/// 占位执行器：只记录已加载组件，不执行任何插件代码（wasmtime 宿主接入前使用）。
#[derive(Debug, Default)]
pub struct StubRuntime {
    components: BTreeMap<String, Vec<u8>>,
}

impl StubRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn loaded_ids(&self) -> Vec<&str> {
        self.components.keys().map(String::as_str).collect()
    }

    pub fn component(&self, plugin_id: &str) -> Option<&[u8]> {
        self.components.get(plugin_id).map(Vec::as_slice)
    }
}

impl PluginRuntime for StubRuntime {
    fn load(&mut self, manifest: &PluginManifest, component: &[u8]) -> Result<(), PluginError> {
        if component.is_empty() {
            return Err(PluginError::Package("插件组件载荷为空".to_owned()));
        }
        self.components
            .insert(manifest.id.clone(), component.to_vec());
        Ok(())
    }

    fn unload(&mut self, plugin_id: &str) -> Result<(), PluginError> {
        self.components.remove(plugin_id);
        Ok(())
    }

    fn on_event(&mut self, _plugin_id: &str, _event: &Event) -> Result<(), PluginError> {
        Ok(())
    }
}

/// 一条插件日志（`atlas.log` 导入函数产生；由宿主收集，供控制台输出与后续日志上报）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLogLine {
    pub plugin_id: String,
    /// 日志级别（原型 ABI v1：0=info，1=warn，2=error）。
    pub level: i32,
    pub message: String,
}

/// 插件失败策略（FR-PLG-15：超阈禁用插件；`max_consecutive_failures == 0` 表示不自动禁用）。
///
/// 当前原型按"连续失败次数"判定（事件回调失败/panic 计一次，成功回调清零；重新加载清零）；
/// 时间窗与退避策略待后续增量。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailurePolicy {
    pub max_consecutive_failures: usize,
}

impl Default for FailurePolicy {
    fn default() -> Self {
        Self {
            max_consecutive_failures: 3,
        }
    }
}

/// 一条插件失败记录（发现、依赖、执行器加载/卸载、事件回调、自动禁用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginFailure {
    pub plugin_id: String,
    /// 失败阶段：`discover` / `resolve` / `load` / `unload` / `reload` / `enable` / `event`。
    pub stage: &'static str,
    pub message: String,
}

/// 结构化插件摘要（供查询反馈 `query.request@v1 kind=plugins` 与状态上报使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSummary {
    pub id: String,
    pub version: String,
    pub state: PluginState,
    pub file_name: String,
    pub enabled: bool,
    /// manifest 错误或加载异常时的可读说明。
    pub error: Option<String>,
}

/// 已安装插件的状态（供 `plugin list` / `info` 展示）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginState {
    Loaded,
    Disabled,
    NotLoaded,
    ManifestError,
}

impl PluginState {
    pub fn label(self) -> &'static str {
        match self {
            PluginState::Loaded => "已加载",
            PluginState::Disabled => "已禁用",
            PluginState::NotLoaded => "未加载",
            PluginState::ManifestError => "manifest 错误",
        }
    }
}

#[derive(Debug, Clone)]
struct InstalledEntry {
    file_name: String,
    path: PathBuf,
    enabled: bool,
    package: Option<AtlasPackage>,
    manifest_error: Option<String>,
    fingerprint: u64,
}

impl InstalledEntry {
    fn plugin_id(&self) -> Option<&str> {
        self.package.as_ref().map(|p| p.manifest.id.as_str())
    }
}

#[derive(Debug, Clone)]
struct LoadedPlugin {
    id: String,
    file_name: String,
    fingerprint: u64,
    manifest: PluginManifest,
    /// 本次加载后成功分发的事件数（供 `plugin info` 诊断；重载后清零）。
    events_delivered: usize,
    /// 连续事件失败次数（成功回调清零；达到 [`FailurePolicy::max_consecutive_failures`] 自动卸载）。
    consecutive_failures: usize,
    /// 签名策略 `warn` 下的加载告警（`plugin info`/加载消息可见）。
    signature_warning: Option<String>,
    /// 事件订阅模式（`atlas.subscribe`；`None` = 未限制，接收全部事件）。
    subscriptions: Option<Vec<String>>,
}

fn format_failure(failure: &PluginFailure) -> String {
    format!(
        "插件 `{}` [{}] {}",
        failure.plugin_id, failure.stage, failure.message
    )
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn fingerprint(package: &AtlasPackage) -> u64 {
    let mut bytes = package.manifest.to_yaml().into_bytes();
    bytes.extend_from_slice(&package.payload);
    fnv1a(&bytes)
}

fn scan(plugin_dirs: &[PathBuf]) -> Vec<InstalledEntry> {
    let mut entries = Vec::new();
    for dir in plugin_dirs {
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = read_dir
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect();
        paths.sort();
        for path in paths {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let enabled = !name.ends_with(".disabled");
            if path.is_dir() {
                // 只有含 manifest 的目录或 `.disabled` 目录才算原生插件（Python 插件目录等忽略）。
                if !path.join(MANIFEST_FILE_NAME).is_file() && !name.ends_with(".disabled") {
                    continue;
                }
            } else if !(name.ends_with(".atlas") || name.ends_with(".atlas.disabled")) {
                continue;
            }
            let (package, manifest_error, fingerprint_value) = match AtlasPackage::load(&path) {
                Ok(package) => {
                    let fp = fingerprint(&package);
                    (Some(package), None, fp)
                }
                Err(error) => (None, Some(error.to_string()), 0),
            };
            entries.push(InstalledEntry {
                file_name: name.to_owned(),
                path,
                enabled,
                package,
                manifest_error,
                fingerprint: fingerprint_value,
            });
        }
    }
    entries
}

/// 插件宿主（注册表 + 生命周期）。
pub struct PluginHost {
    plugin_dirs: Vec<PathBuf>,
    runtime: Box<dyn PluginRuntime>,
    installed: Vec<InstalledEntry>,
    loaded: Vec<LoadedPlugin>,
    failures: Vec<PluginFailure>,
    failure_policy: FailurePolicy,
    signature_policy: SignaturePolicy,
    trust_store: TrustStore,
    logs: Vec<PluginLogLine>,
    commands: BTreeMap<String, PluginCommand>,
}

impl PluginHost {
    pub fn new(plugin_dirs: Vec<PathBuf>, runtime: Box<dyn PluginRuntime>) -> Self {
        Self {
            plugin_dirs,
            runtime,
            installed: Vec::new(),
            loaded: Vec::new(),
            failures: Vec::new(),
            failure_policy: FailurePolicy::default(),
            signature_policy: SignaturePolicy::default(),
            trust_store: TrustStore::default(),
            logs: Vec::new(),
            commands: BTreeMap::new(),
        }
    }

    /// 设置签名校验策略与信任根/吊销列表（默认 `warn` + 空信任根；`off` 不校验）。
    pub fn with_signature_policy(
        mut self,
        policy: SignaturePolicy,
        trust_store: TrustStore,
    ) -> Self {
        self.signature_policy = policy;
        self.trust_store = trust_store;
        self
    }

    /// 设置插件配置存储根目录（宿主的 `config/`；插件配置落 `<root>/<plugin_id>/config.yml`）。
    pub fn with_config_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.runtime.set_config_dir(dir.into());
        self
    }

    /// 运行时更新插件配置存储根目录（已有实例同步更新路径）。
    pub fn set_config_dir(&mut self, dir: impl Into<PathBuf>) {
        self.runtime.set_config_dir(dir.into());
    }

    /// 设置插件可见的权限快照（`atlas.permission_level` 查询用；CLI 在权限变化后同步）。
    pub fn with_permissions(mut self, permissions: PermissionFile) -> Self {
        self.runtime.set_permissions(&permissions);
        self
    }

    /// 运行时更新插件可见的权限快照（值未变化时不通知执行器；已有实例同步更新）。
    pub fn set_permissions(&mut self, permissions: &PermissionFile) {
        self.runtime.set_permissions(permissions);
    }

    pub fn set_signature_policy(&mut self, policy: SignaturePolicy) {
        self.signature_policy = policy;
    }

    pub fn set_trust_store(&mut self, trust_store: TrustStore) {
        self.trust_store = trust_store;
    }

    pub fn signature_policy(&self) -> SignaturePolicy {
        self.signature_policy
    }

    pub fn trust_store(&self) -> &TrustStore {
        &self.trust_store
    }

    /// 使用占位执行器（只登记组件、不执行 WASM）构造。
    pub fn with_stub_runtime(plugin_dirs: Vec<PathBuf>) -> Self {
        Self::new(plugin_dirs, Box::new(StubRuntime::new()))
    }

    /// 设置失败策略（默认连续失败 3 次自动禁用；`max_consecutive_failures = 0` 关闭自动禁用）。
    pub fn with_failure_policy(mut self, policy: FailurePolicy) -> Self {
        self.failure_policy = policy;
        self
    }

    pub fn set_failure_policy(&mut self, policy: FailurePolicy) {
        self.failure_policy = policy;
    }

    pub fn failure_policy(&self) -> FailurePolicy {
        self.failure_policy
    }

    /// 重新扫描插件目录（只更新已安装清单，不改动当前已加载实例）。
    pub fn refresh(&mut self) {
        self.installed = scan(&self.plugin_dirs);
    }

    pub fn failures(&self) -> &[PluginFailure] {
        &self.failures
    }

    /// 全部失败记录的可读行（供诊断/`plugin info` 之外的查询）。
    pub fn failure_lines(&self) -> Vec<String> {
        self.failures.iter().map(format_failure).collect()
    }

    /// 取走宿主收集到的插件日志（按产生顺序；CLI 控制台输出用）。
    pub fn take_logs(&mut self) -> Vec<PluginLogLine> {
        std::mem::take(&mut self.logs)
    }

    /// 把执行器收集的日志与能力违规并入宿主（在每次执行器调用后调用）。
    ///
    /// 能力违规（调用未声明权限的 host API）记为 `stage="permission"` 失败；
    /// 不计入连续事件失败（不会仅因权限拒绝触发自动禁用）。
    fn drain_runtime_logs(&mut self) {
        self.logs.extend(self.runtime.take_logs());
        for violation in self.runtime.take_violations() {
            self.record_failure(
                &violation.plugin_id,
                "permission",
                format!(
                    "未声明 `{}` 权限，调用 `atlas.{}` 被拒绝",
                    violation.capability, violation.api
                ),
            );
        }
    }

    /// 把执行器报告的命令注册并入宿主命令表：校验插件已声明 `command.register` 权限、
    /// `prefix`/`name` 合法且完整触发词（`prefix + name`）不在保留命名空间、不与已有触发词冲突
    /// （未声明权限被拒绝并记录，FR-PLG-11）。
    ///
    /// 重名检查与命令表键都是完整触发词：`!!pb`、`@foo`、`@@bar` 互不冲突；`@foo` 与 `@@foo` 也不冲突。
    fn drain_registrations(&mut self) {
        let registrations = self.runtime.take_command_registrations();
        for registration in registrations {
            let Some(plugin) = self
                .loaded
                .iter()
                .find(|plugin| plugin.id == registration.plugin_id)
            else {
                continue; // 插件已卸载：忽略迟到的注册
            };
            let trigger = format!("{}{}", registration.prefix, registration.name);
            if !plugin.manifest.has_permission("command.register") {
                self.record_failure(
                    &registration.plugin_id,
                    "command",
                    format!("未声明 `command.register` 权限，命令 `{trigger}` 注册被拒绝"),
                );
                continue;
            }
            if let Err(reason) = validate_command_identity(&registration.prefix, &registration.name)
            {
                self.record_failure(
                    &registration.plugin_id,
                    "command",
                    format!("命令注册被拒绝（`{trigger}`）：{reason}"),
                );
                continue;
            }
            if let Some(existing) = self.commands.get(&trigger) {
                self.record_failure(
                    &registration.plugin_id,
                    "command",
                    format!(
                        "命令 `{trigger}` 已被插件 `{}` 注册，忽略重复注册",
                        existing.plugin_id
                    ),
                );
                continue;
            }
            self.commands.insert(
                trigger,
                PluginCommand {
                    plugin_id: registration.plugin_id.clone(),
                    prefix: registration.prefix.clone(),
                    name: registration.name.clone(),
                    description: registration.description.clone(),
                    level: registration.level.min(4),
                    spec: None,
                },
            );
        }
    }

    /// 把执行器报告的事件订阅快照并入已加载插件（未限制 → 保持/恢复为全部事件）。
    fn drain_subscriptions(&mut self) {
        for update in self.runtime.take_subscriptions() {
            if let Some(loaded) = self
                .loaded
                .iter_mut()
                .find(|plugin| plugin.id == update.plugin_id)
            {
                loaded.subscriptions = if update.patterns.is_empty() {
                    None
                } else {
                    Some(update.patterns)
                };
            }
        }
    }

    /// 把执行器报告的命令参数规格并入命令表：按完整触发词 `prefix + name` 归属校验，
    /// 规格解析失败/命令未注册/不属于本插件时记入 `failures`（`stage="command"`）并忽略。
    fn drain_command_args(&mut self) {
        for update in self.runtime.take_command_args() {
            if self
                .loaded
                .iter()
                .all(|plugin| plugin.id != update.plugin_id)
            {
                continue; // 插件已卸载：忽略迟到的规格
            }
            let trigger = format!("{}{}", update.prefix, update.name);
            let Some(command) = self.commands.get(&trigger) else {
                self.record_failure(
                    &update.plugin_id,
                    "command",
                    format!(
                        "参数规格设置失败：命令 `{trigger}` 未注册（先调用 `atlas.register_command*`）"
                    ),
                );
                continue;
            };
            if command.plugin_id != update.plugin_id {
                self.record_failure(
                    &update.plugin_id,
                    "command",
                    format!(
                        "参数规格设置失败：命令 `{trigger}` 属于插件 `{}`，不能由 `{}` 设置",
                        command.plugin_id, update.plugin_id
                    ),
                );
                continue;
            }
            match command_args::parse_arg_spec(&update.spec) {
                Ok(spec) => {
                    if let Some(command) = self.commands.get_mut(&trigger) {
                        command.spec = Some(spec);
                    }
                }
                Err(reason) => self.record_failure(
                    &update.plugin_id,
                    "command",
                    format!("命令 `{trigger}` 参数规格无效：{reason}"),
                ),
            }
        }
    }

    /// 移除某插件的全部已注册命令（卸载/禁用/重载/自动禁用时）。
    fn remove_commands_of(&mut self, plugin_id: &str) {
        self.commands
            .retain(|_, command| command.plugin_id != plugin_id);
    }

    /// 已注册的插件命令（按完整触发词排序；`!!help`、`plugin info` 与补全用）。
    pub fn registered_commands(&self) -> Vec<PluginCommandInfo> {
        self.commands
            .iter()
            .map(|(trigger, command)| PluginCommandInfo {
                prefix: command.prefix.clone(),
                name: command.name.clone(),
                trigger: trigger.clone(),
                description: command.description.clone(),
                level: command.level,
                plugin_id: command.plugin_id.clone(),
                usage: command.spec.as_deref().map(command_args::usage_of),
            })
            .collect()
    }

    /// 执行插件命令（完整触发词 `trigger`，如 `!!pb`、`@foo`、`@@bar`）：权限检查 → 参数数量校验 →
    /// 执行器 `atlas_on_command`（`name` 传完整触发词）→ 回复行；未知触发词返回 `None`。
    /// 失败记入 `failures`（`stage="command"`）；日志照常收集。
    pub fn execute_command(
        &mut self,
        trigger: &str,
        args: &str,
        source_level: u8,
        source: &str,
    ) -> Option<PluginControlOutcome> {
        let command = self.commands.get(trigger)?.clone();
        let plugin_id = command.plugin_id.clone();
        if source_level < command.level {
            let required =
                PermissionLevel::from_u8(command.level).unwrap_or(PermissionLevel::Owner);
            return Some(PluginControlOutcome::failed(format!(
                "权限不足：命令 `{trigger}` 需要 {} ({}) 权限",
                required.name(),
                required.as_u8()
            )));
        }
        if let Some(spec) = command.spec.as_ref() {
            if let Err(reason) = command_args::validate_arg_count(spec, args) {
                return Some(PluginControlOutcome::failed(format!(
                    "参数错误：{reason}；用法 `{trigger} {}`",
                    command_args::usage_of(spec)
                )));
            }
        }
        let result = self
            .runtime
            .on_command(&plugin_id, trigger, args, source_level, source);
        self.drain_runtime_logs();
        self.drain_registrations();
        self.drain_subscriptions();
        self.drain_command_args();
        match result {
            Ok(replies) => Some(PluginControlOutcome::ok(replies)),
            Err(error) => {
                self.record_failure(
                    &plugin_id,
                    "command",
                    format!("命令 `{trigger}` 执行失败：{error}"),
                );
                Some(PluginControlOutcome::failed(format!(
                    "插件 `{plugin_id}` 命令 `{trigger}` 执行失败：{error}"
                )))
            }
        }
    }

    /// 插件命令参数补全候选（当前输入位置；`trigger` 为完整触发词，`args_prefix` 为触发词之后的
    /// 原始参数文本；候选不含触发词本身）。
    pub fn suggest_args(&mut self, trigger: &str, args_prefix: &str) -> Vec<String> {
        let Some(command) = self.commands.get(trigger) else {
            return Vec::new();
        };
        let Some(spec) = command.spec.as_ref() else {
            return Vec::new();
        };
        command_args::suggest_candidates(spec, args_prefix)
    }

    /// 事件回调/自动禁用失败的可读行（供控制循环增量输出；加载类失败由命令消息呈现）。
    pub fn event_failure_lines(&self) -> Vec<String> {
        self.failures
            .iter()
            .filter(|failure| {
                failure.stage == "event"
                    || failure.stage == "disable"
                    || failure.stage == "permission"
            })
            .map(format_failure)
            .collect()
    }

    pub fn loaded_ids(&self) -> Vec<&str> {
        self.loaded
            .iter()
            .map(|plugin| plugin.id.as_str())
            .collect()
    }

    pub fn plugin_dirs(&self) -> &[PathBuf] {
        &self.plugin_dirs
    }

    fn record_failure(&mut self, plugin_id: &str, stage: &'static str, message: String) {
        self.failures.push(PluginFailure {
            plugin_id: plugin_id.to_owned(),
            stage,
            message,
        });
    }

    fn load_outcome(messages: Vec<String>) -> PluginControlOutcome {
        PluginControlOutcome::ok(messages)
    }

    fn failed_outcome(message: String) -> PluginControlOutcome {
        PluginControlOutcome::failed(message)
    }

    /// 校验并加载一个已启用的已安装条目（不修改 `loaded`，由调用方推入）。
    fn try_load(&mut self, entry: &InstalledEntry) -> Result<LoadedPlugin, PluginError> {
        if !entry.enabled {
            return Err(PluginError::Manifest(format!(
                "插件文件 `{}` 处于禁用状态",
                entry.file_name
            )));
        }
        let Some(package) = &entry.package else {
            return Err(PluginError::Manifest(
                entry
                    .manifest_error
                    .clone()
                    .unwrap_or_else(|| "manifest 无效".to_owned()),
            ));
        };
        let manifest = package.manifest.clone();
        if let Some(existing) = self.loaded.iter().find(|plugin| plugin.id == manifest.id) {
            return Err(PluginError::Manifest(format!(
                "插件 `{}` 已加载（文件：{}）",
                existing.id, existing.file_name
            )));
        }
        for dependency in &manifest.dependencies {
            let Some(loaded) = self.loaded.iter().find(|plugin| plugin.id == dependency.id) else {
                return Err(PluginError::Dependency(format!(
                    "依赖 `{}`（要求 {}）未加载",
                    dependency.id, dependency.requirement
                )));
            };
            if !dependency.requirement.matches(loaded.manifest.version) {
                return Err(PluginError::Dependency(format!(
                    "依赖 `{}` 要求 {}，已加载版本为 {}",
                    dependency.id, dependency.requirement, loaded.manifest.version
                )));
            }
        }
        // 签名策略（FR-PLG-16）：在实例化/执行插件前校验；`enforce` 未通过直接拒绝加载。
        let signature_warning = match self.signature_policy {
            SignaturePolicy::Off => None,
            policy => {
                let verdict = package.verify(signature::unix_now(), &self.trust_store);
                match signature::apply_policy(&verdict, policy) {
                    Ok(None) => None,
                    Ok(Some(detail)) => Some(format!(
                        "警告：插件 `{}` {detail}（策略 warn，仍加载）",
                        manifest.id
                    )),
                    Err(error) => return Err(error),
                }
            }
        };
        let load_result = self.runtime.load(&manifest, &package.payload);
        // `atlas_on_load` 期间产生的日志也要收集（即使 on_load 失败）。
        self.drain_runtime_logs();
        load_result.map_err(|error| PluginError::Io(format!("执行器加载失败：{error}")))?;
        Ok(LoadedPlugin {
            id: manifest.id.clone(),
            file_name: entry.file_name.clone(),
            fingerprint: entry.fingerprint,
            manifest,
            events_delivered: 0,
            consecutive_failures: 0,
            signature_warning,
            subscriptions: None,
        })
    }

    /// `plugin list`：列出已安装插件与状态。
    pub fn list(&mut self) -> PluginControlOutcome {
        self.refresh();
        let mut lines = Vec::new();
        if self.installed.is_empty() {
            lines.push("没有已安装的插件".to_owned());
        }
        for entry in &self.installed {
            let (id, version) = match &entry.package {
                Some(package) => (
                    package.manifest.id.clone(),
                    package.manifest.version.to_string(),
                ),
                None => (entry.file_name.clone(), "?".to_owned()),
            };
            let state = if self.loaded.iter().any(|plugin| plugin.id == id) {
                PluginState::Loaded
            } else if !entry.enabled {
                PluginState::Disabled
            } else if entry.package.is_none() {
                PluginState::ManifestError
            } else {
                PluginState::NotLoaded
            };
            let mut line = format!(
                "{id} ({version}) [{}] 文件：{}",
                state.label(),
                entry.file_name
            );
            if let Some(error) = &entry.manifest_error {
                line.push_str(&format!("；错误：{error}"));
            }
            lines.push(line);
        }
        for loaded in &self.loaded {
            if !self
                .installed
                .iter()
                .any(|entry| entry.plugin_id() == Some(loaded.id.as_str()))
            {
                lines.push(format!(
                    "{} ({}) [已加载，文件缺失]",
                    loaded.id, loaded.manifest.version
                ));
            }
        }
        lines.push(format!(
            "已加载 {} 个 / 已安装 {} 个",
            self.loaded.len(),
            self.installed.len()
        ));
        Self::load_outcome(lines)
    }

    /// 结构化插件列表摘要（按 `plugin list` 的同一顺序与状态判定）。
    pub fn plugin_summaries(&mut self) -> Vec<PluginSummary> {
        self.refresh();
        let mut summaries = Vec::new();
        for entry in &self.installed {
            let (id, version) = match &entry.package {
                Some(package) => (
                    package.manifest.id.clone(),
                    package.manifest.version.to_string(),
                ),
                None => (entry.file_name.clone(), String::new()),
            };
            let state = if self.loaded.iter().any(|plugin| plugin.id == id) {
                PluginState::Loaded
            } else if !entry.enabled {
                PluginState::Disabled
            } else if entry.package.is_none() {
                PluginState::ManifestError
            } else {
                PluginState::NotLoaded
            };
            summaries.push(PluginSummary {
                id,
                version,
                state,
                file_name: entry.file_name.clone(),
                enabled: entry.enabled,
                error: entry.manifest_error.clone(),
            });
        }
        for loaded in &self.loaded {
            if !self
                .installed
                .iter()
                .any(|entry| entry.plugin_id() == Some(loaded.id.as_str()))
            {
                summaries.push(PluginSummary {
                    id: loaded.id.clone(),
                    version: loaded.manifest.version.to_string(),
                    state: PluginState::Loaded,
                    file_name: loaded.file_name.clone(),
                    enabled: true,
                    error: Some("文件缺失".to_owned()),
                });
            }
        }
        summaries
    }

    /// `plugin info <plugin_id>`：显示插件详情。
    pub fn info(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.refresh();
        let entry = self
            .installed
            .iter()
            .find(|entry| entry.plugin_id() == Some(plugin_id));
        let loaded = self.loaded.iter().find(|plugin| plugin.id == plugin_id);
        if entry.is_none() && loaded.is_none() {
            return Self::failed_outcome(format!("找不到插件 `{plugin_id}`"));
        }
        let manifest = entry
            .and_then(|entry| entry.package.as_ref().map(|package| &package.manifest))
            .or_else(|| loaded.map(|plugin| &plugin.manifest));
        let mut lines = Vec::new();
        if let Some(manifest) = manifest {
            lines.push(format!("插件 ID：{}", manifest.id));
            lines.push(format!("版本：{}", manifest.version));
            lines.push(format!("入口：{}", manifest.entry));
            lines.push(format!(
                "权限：{}",
                if manifest.permissions.is_empty() {
                    "（无）".to_owned()
                } else {
                    manifest.permissions.join(", ")
                }
            ));
            let dependencies: Vec<String> = manifest
                .dependencies
                .iter()
                .map(|dependency| dependency.describe())
                .collect();
            lines.push(format!(
                "依赖：{}",
                if dependencies.is_empty() {
                    "（无）".to_owned()
                } else {
                    dependencies.join(", ")
                }
            ));
        }
        if let Some(entry) = entry {
            let state = if self.loaded.iter().any(|plugin| plugin.id == plugin_id) {
                PluginState::Loaded
            } else if !entry.enabled {
                PluginState::Disabled
            } else if entry.package.is_none() {
                PluginState::ManifestError
            } else {
                PluginState::NotLoaded
            };
            lines.push(format!("状态：{}", state.label()));
            lines.push(format!("文件：{}", entry.file_name));
            if let Some(package) = &entry.package {
                match &package.signature {
                    None => lines.push("签名：未签名".to_owned()),
                    Some(signature) => lines.push(format!(
                        "签名：Ed25519 公钥 {}（签发时间 {}，过期 {}）",
                        signature.public_key_hex(),
                        signature.signed_at,
                        if signature.expires_at == 0 {
                            "无".to_owned()
                        } else {
                            signature.expires_at.to_string()
                        }
                    )),
                }
            }
            if let Some(error) = &entry.manifest_error {
                lines.push(format!("错误：{error}"));
            }
        } else {
            lines.push("状态：已加载（文件缺失）".to_owned());
        }
        if let Some(loaded) = loaded {
            let subscription = match &loaded.subscriptions {
                None => "全部事件".to_owned(),
                Some(patterns) => patterns.join(", "),
            };
            lines.push(format!("订阅：{subscription}"));
            lines.push(format!("已分发事件：{}", loaded.events_delivered));
            lines.push(format!("连续失败：{}", loaded.consecutive_failures));
        }
        let owned_commands: Vec<String> = self
            .commands
            .iter()
            .filter(|(_, command)| command.plugin_id == plugin_id)
            .map(|(trigger, command)| match &command.spec {
                Some(spec) => format!("{trigger} {}", command_args::usage_of(spec)),
                None => trigger.clone(),
            })
            .collect();
        if !owned_commands.is_empty() {
            lines.push(format!("命令：{}", owned_commands.join(", ")));
        }
        let plugin_failures: Vec<&PluginFailure> = self
            .failures
            .iter()
            .filter(|failure| failure.plugin_id == plugin_id)
            .collect();
        if !plugin_failures.is_empty() {
            lines.push(format!("失败记录：{}", plugin_failures.len()));
            if let Some(last) = plugin_failures.last() {
                lines.push(format!("最近错误：[{}] {}", last.stage, last.message));
            }
        }
        Self::load_outcome(lines)
    }

    /// `plugin load <file_name>`：加载一个已启用但未加载的插件（依赖须已加载）。
    pub fn load(&mut self, file_name: &str) -> PluginControlOutcome {
        self.refresh();
        let Some(entry) = self
            .installed
            .iter()
            .find(|entry| entry.file_name == file_name)
            .cloned()
        else {
            return Self::failed_outcome(format!("找不到插件文件 `{file_name}`"));
        };
        if !entry.enabled {
            return Self::failed_outcome(format!(
                "插件文件 `{file_name}` 处于禁用状态，请先 `!!atlas plugin enable {file_name}`"
            ));
        }
        let label = entry
            .plugin_id()
            .map(str::to_owned)
            .unwrap_or_else(|| entry.file_name.clone());
        match self.try_load(&entry) {
            Ok(loaded) => {
                let message = format!("已加载插件 `{}` ({})", loaded.id, loaded.manifest.version);
                let warning = loaded.signature_warning.clone();
                self.loaded.push(loaded);
                self.drain_registrations();
                self.drain_subscriptions();
                self.drain_command_args();
                let mut messages = vec![message];
                if let Some(warning) = warning {
                    messages.push(warning);
                }
                Self::load_outcome(messages)
            }
            Err(error) => {
                self.record_failure(&label, "load", error.to_string());
                Self::failed_outcome(format!("加载插件 `{file_name}` 失败：{error}"))
            }
        }
    }

    /// `plugin enable <file_name>`：把 `.disabled` 文件/目录改回启用并尝试加载。
    pub fn enable(&mut self, file_name: &str) -> PluginControlOutcome {
        self.refresh();
        let Some(entry) = self
            .installed
            .iter()
            .find(|entry| entry.file_name == file_name)
            .cloned()
        else {
            return Self::failed_outcome(format!("找不到插件文件 `{file_name}`"));
        };
        if entry.enabled {
            return Self::failed_outcome(format!("插件文件 `{file_name}` 已是启用状态"));
        }
        let Some(target_name) = file_name.strip_suffix(".disabled") else {
            return Self::failed_outcome(format!(
                "插件文件 `{file_name}` 不以 `.disabled` 结尾，无法启用"
            ));
        };
        let target_path = entry.path.with_file_name(target_name);
        if target_path.exists() {
            return Self::failed_outcome(format!(
                "启用失败：目标路径已存在 {}",
                target_path.display()
            ));
        }
        if let Err(error) = std::fs::rename(&entry.path, &target_path) {
            return Self::failed_outcome(format!("启用失败（重命名）：{error}"));
        }
        self.refresh();
        let Some(new_entry) = self
            .installed
            .iter()
            .find(|entry| entry.file_name == target_name)
            .cloned()
        else {
            return Self::failed_outcome(format!("已重命名 `{file_name}`，但未能重新发现该插件"));
        };
        let label = new_entry
            .plugin_id()
            .map(str::to_owned)
            .unwrap_or_else(|| target_name.to_owned());
        match self.try_load(&new_entry) {
            Ok(loaded) => {
                let message = format!(
                    "已启用并加载插件 `{}` ({})",
                    loaded.id, loaded.manifest.version
                );
                let warning = loaded.signature_warning.clone();
                self.loaded.push(loaded);
                self.drain_registrations();
                self.drain_subscriptions();
                self.drain_command_args();
                let mut messages = vec![message];
                if let Some(warning) = warning {
                    messages.push(warning);
                }
                Self::load_outcome(messages)
            }
            Err(error) => {
                self.record_failure(&label, "enable", error.to_string());
                Self::failed_outcome(format!(
                    "已启用插件文件 `{target_name}`，但加载失败：{error}"
                ))
            }
        }
    }

    /// `plugin disable <plugin_id>`：卸载（如有依赖者则拒绝）并把文件改名为 `.disabled`。
    pub fn disable(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.refresh();
        let Some(entry) = self
            .installed
            .iter()
            .find(|entry| entry.enabled && entry.plugin_id() == Some(plugin_id))
            .cloned()
        else {
            return Self::failed_outcome(format!("找不到已启用的插件 `{plugin_id}`"));
        };
        if self.loaded.iter().any(|plugin| plugin.id == plugin_id) {
            let dependents: Vec<String> = self
                .loaded
                .iter()
                .filter(|plugin| {
                    plugin.id != plugin_id
                        && plugin
                            .manifest
                            .dependencies
                            .iter()
                            .any(|dependency| dependency.id == plugin_id)
                })
                .map(|plugin| plugin.id.clone())
                .collect();
            if !dependents.is_empty() {
                return Self::failed_outcome(format!(
                    "插件 `{plugin_id}` 被以下已加载插件依赖：{}；请先卸载或禁用它们",
                    dependents.join(", ")
                ));
            }
            if let Err(error) = self.runtime.unload(plugin_id) {
                self.record_failure(plugin_id, "disable", error.to_string());
                return Self::failed_outcome(format!("卸载插件 `{plugin_id}` 失败：{error}"));
            }
            self.loaded.retain(|plugin| plugin.id != plugin_id);
            self.remove_commands_of(plugin_id);
        }
        let new_name = format!("{}.disabled", entry.file_name);
        let target_path = entry.path.with_file_name(&new_name);
        if target_path.exists() {
            return Self::failed_outcome(format!(
                "禁用失败：目标路径已存在 {}",
                target_path.display()
            ));
        }
        match std::fs::rename(&entry.path, &target_path) {
            Ok(()) => {
                self.refresh();
                Self::load_outcome(vec![format!(
                    "已禁用插件 `{plugin_id}`（文件重命名为 `{new_name}`）"
                )])
            }
            Err(error) => Self::failed_outcome(format!("禁用失败（重命名）：{error}")),
        }
    }

    /// `plugin unload <plugin_id>`：卸载已加载插件；存在已加载依赖者时拒绝。
    pub fn unload(&mut self, plugin_id: &str) -> PluginControlOutcome {
        let Some(position) = self.loaded.iter().position(|plugin| plugin.id == plugin_id) else {
            return Self::failed_outcome(format!("插件 `{plugin_id}` 未加载"));
        };
        let dependents: Vec<String> = self
            .loaded
            .iter()
            .filter(|plugin| {
                plugin.id != plugin_id
                    && plugin
                        .manifest
                        .dependencies
                        .iter()
                        .any(|dependency| dependency.id == plugin_id)
            })
            .map(|plugin| plugin.id.clone())
            .collect();
        if !dependents.is_empty() {
            return Self::failed_outcome(format!(
                "插件 `{plugin_id}` 被以下已加载插件依赖：{}；请先卸载它们",
                dependents.join(", ")
            ));
        }
        let unload_result = self.runtime.unload(plugin_id);
        self.drain_runtime_logs();
        self.remove_commands_of(plugin_id);
        match unload_result {
            Ok(()) => {
                self.loaded.remove(position);
                Self::load_outcome(vec![format!("已卸载插件 `{plugin_id}`")])
            }
            Err(error) => {
                self.record_failure(plugin_id, "unload", error.to_string());
                Self::failed_outcome(format!("卸载插件 `{plugin_id}` 失败：{error}"))
            }
        }
    }

    /// `plugin reload <plugin_id>`：按依赖闭包卸载并重新读取磁盘内容后重载。
    pub fn reload(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.refresh();
        if !self.loaded.iter().any(|plugin| plugin.id == plugin_id) {
            return Self::failed_outcome(format!(
                "插件 `{plugin_id}` 未加载（只能重载已加载插件）"
            ));
        }
        // 依赖闭包：目标及其传递依赖者（已加载）。
        let mut closure = vec![plugin_id.to_owned()];
        loop {
            let mut added = false;
            for plugin in &self.loaded {
                if !closure.contains(&plugin.id)
                    && plugin
                        .manifest
                        .dependencies
                        .iter()
                        .any(|dependency| closure.contains(&dependency.id))
                {
                    closure.push(plugin.id.clone());
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        let order: Vec<String> = self
            .loaded
            .iter()
            .map(|plugin| plugin.id.clone())
            .filter(|id| closure.contains(id))
            .collect();
        let mut messages = Vec::new();
        let mut failures = 0usize;
        for id in order.iter().rev() {
            if let Err(error) = self.runtime.unload(id) {
                self.record_failure(id, "reload", error.to_string());
                messages.push(format!("卸载插件 `{id}` 失败：{error}"));
            }
            self.loaded.retain(|plugin| &plugin.id != id);
            self.remove_commands_of(id);
        }
        self.drain_runtime_logs();
        for id in &order {
            let entry = self
                .installed
                .iter()
                .find(|entry| entry.enabled && entry.plugin_id() == Some(id.as_str()))
                .cloned();
            let Some(entry) = entry else {
                failures += 1;
                self.record_failure(id, "reload", "插件文件不存在或已禁用".to_owned());
                messages.push(format!("重载插件 `{id}` 失败：插件文件不存在或已禁用"));
                continue;
            };
            match self.try_load(&entry) {
                Ok(loaded) => {
                    messages.push(format!(
                        "已重载插件 `{}` ({})",
                        loaded.id, loaded.manifest.version
                    ));
                    if let Some(warning) = loaded.signature_warning.clone() {
                        messages.push(warning);
                    }
                    self.loaded.push(loaded);
                    self.drain_registrations();
                    self.drain_subscriptions();
                    self.drain_command_args();
                }
                Err(error) => {
                    failures += 1;
                    self.record_failure(id, "reload", error.to_string());
                    messages.push(format!("重载插件 `{id}` 失败：{error}"));
                }
            }
        }
        PluginControlOutcome {
            ok: failures == 0,
            messages,
        }
    }

    /// `plugin reloadall`：重新加载所有未禁用插件（未变化的也重建实例）。
    pub fn reload_all(&mut self) -> PluginControlOutcome {
        self.reconcile(true)
    }

    /// `reload plugin`：把运行集合同步到启用集合——卸载已移除/禁用的、重载有变化的、加载新增的，
    /// 未变化的已加载插件保持不动。
    pub fn reload_changed(&mut self) -> PluginControlOutcome {
        self.reconcile(false)
    }

    fn reconcile(&mut self, force: bool) -> PluginControlOutcome {
        self.refresh();
        let enabled: Vec<InstalledEntry> = self
            .installed
            .iter()
            .filter(|entry| entry.enabled)
            .cloned()
            .collect();
        let enabled_ids: Vec<String> = enabled
            .iter()
            .filter_map(|entry| entry.plugin_id().map(str::to_owned))
            .collect();
        let mut messages = Vec::new();
        let mut failures = 0usize;

        // 1) 卸载已不再启用（或文件消失）的已加载插件（逆序）。
        let mut unloaded = 0usize;
        let mut index = self.loaded.len();
        while index > 0 {
            index -= 1;
            let id = self.loaded[index].id.clone();
            if !enabled_ids.contains(&id) {
                let _ = self.runtime.unload(&id);
                self.loaded.remove(index);
                self.remove_commands_of(&id);
                messages.push(format!("已卸载插件 `{id}`"));
                unloaded += 1;
            }
        }

        // 2) 清理依赖不再满足的已加载插件（逆序循环），保持不变量。
        loop {
            let mut removed_any = false;
            let mut index = self.loaded.len();
            while index > 0 {
                index -= 1;
                let unmet = self.loaded[index]
                    .manifest
                    .dependencies
                    .iter()
                    .any(|dependency| {
                        match self.loaded.iter().find(|plugin| plugin.id == dependency.id) {
                            Some(dep) => !dependency.requirement.matches(dep.manifest.version),
                            None => true,
                        }
                    });
                if unmet {
                    let id = self.loaded[index].id.clone();
                    let _ = self.runtime.unload(&id);
                    self.loaded.remove(index);
                    self.remove_commands_of(&id);
                    messages.push(format!("已卸载插件 `{id}`（依赖不再满足）"));
                    unloaded += 1;
                    removed_any = true;
                }
            }
            if !removed_any {
                break;
            }
        }

        self.drain_runtime_logs();
        // 3) manifest 无效的启用条目记为失败；对有效 manifest 求解加载顺序。
        for entry in enabled.iter().filter(|entry| entry.package.is_none()) {
            failures += 1;
            let label = entry.file_name.clone();
            let error = entry
                .manifest_error
                .clone()
                .unwrap_or_else(|| "manifest 无效".to_owned());
            self.record_failure(&label, "discover", error.clone());
            messages.push(format!("插件 `{}` 无效：{error}", entry.file_name));
        }
        let manifests: Vec<PluginManifest> = enabled
            .iter()
            .filter_map(|entry| {
                entry
                    .package
                    .as_ref()
                    .map(|package| package.manifest.clone())
            })
            .collect();
        let order = match resolve_load_order(&manifests) {
            Ok(order) => order,
            Err(error) => {
                self.record_failure("(全部)", "resolve", error.to_string());
                messages.push(format!("插件依赖解析失败：{error}"));
                return PluginControlOutcome {
                    ok: false,
                    messages,
                };
            }
        };

        // 4) force：卸载所有剩余已加载插件（记录为待重载）。
        let mut previously_loaded: Vec<String> = Vec::new();
        if force {
            let mut index = self.loaded.len();
            while index > 0 {
                index -= 1;
                let id = self.loaded[index].id.clone();
                let _ = self.runtime.unload(&id);
                self.loaded.remove(index);
                self.remove_commands_of(&id);
                previously_loaded.push(id);
            }
            self.drain_runtime_logs();
        }

        // 5) 按依赖顺序加载/重载。
        let mut loaded_count = 0usize;
        let mut reloaded_count = 0usize;
        let mut skipped = 0usize;
        for id in &order {
            let Some(entry) = enabled
                .iter()
                .find(|entry| entry.plugin_id() == Some(id.as_str()))
                .cloned()
            else {
                continue;
            };
            if let Some(position) = self.loaded.iter().position(|plugin| &plugin.id == id) {
                if self.loaded[position].fingerprint == entry.fingerprint {
                    skipped += 1;
                    continue;
                }
                let _ = self.runtime.unload(id);
                self.loaded.remove(position);
                previously_loaded.push(id.clone());
            }
            let was_loaded = previously_loaded.contains(id);
            match self.try_load(&entry) {
                Ok(loaded) => {
                    let version = loaded.manifest.version;
                    let warning = loaded.signature_warning.clone();
                    self.loaded.push(loaded);
                    self.drain_registrations();
                    self.drain_subscriptions();
                    self.drain_command_args();
                    if was_loaded {
                        reloaded_count += 1;
                        messages.push(format!("已重载插件 `{id}` ({version})"));
                    } else {
                        loaded_count += 1;
                        messages.push(format!("已加载插件 `{id}` ({version})"));
                    }
                    if let Some(warning) = warning {
                        messages.push(warning);
                    }
                }
                Err(error) => {
                    failures += 1;
                    self.record_failure(id, "load", error.to_string());
                    messages.push(format!("加载插件 `{id}` 失败：{error}"));
                }
            }
        }
        if loaded_count + reloaded_count + unloaded + failures + skipped > 0 {
            messages.push(format!(
                "插件同步完成：加载 {loaded_count} / 重载 {reloaded_count} / 卸载 {unloaded} / 未变化 {skipped} / 失败 {failures}"
            ));
        }
        PluginControlOutcome {
            ok: failures == 0,
            messages,
        }
    }

    /// 向所有已加载插件分发一条事件（顺序为加载顺序）；单插件失败或 panic 记录并继续（FR-PLG-06/07）。
    ///
    /// 返回本次新增的失败记录；成功分发的事件计入对应插件的 `已分发事件` 计数（`plugin info` 可见）。
    ///
    /// 失败策略（[`FailurePolicy`]）：事件失败/panic 使该插件连续失败计数 +1，成功回调清零；
    /// 达到 `max_consecutive_failures` 时自动卸载该插件（记录 `stage="disable"` 的失败），
    /// 其他插件继续分发；`reload`/`reloadall`/`reload plugin` 或 `plugin load` 可重新加载重试。
    pub fn dispatch_event(&mut self, event: &Event) -> Vec<PluginFailure> {
        let ids: Vec<String> = self.loaded.iter().map(|plugin| plugin.id.clone()).collect();
        let mut new_failures = Vec::new();
        for id in ids {
            // 事件订阅过滤：声明了订阅的插件只接收匹配的事件（未声明 → 接收全部）。
            let subscribed = self
                .loaded
                .iter()
                .find(|plugin| plugin.id == id)
                .and_then(|plugin| plugin.subscriptions.clone());
            if let Some(patterns) = subscribed {
                if !subscription_matches(&patterns, &event.name) {
                    continue;
                }
            }
            let result = catch_unwind(AssertUnwindSafe(|| self.runtime.on_event(&id, event)));
            self.drain_runtime_logs();
            self.drain_registrations();
            self.drain_subscriptions();
            self.drain_command_args();
            let failure = match result {
                Ok(Ok(())) => {
                    if let Some(loaded) = self.loaded.iter_mut().find(|plugin| plugin.id == id) {
                        loaded.events_delivered += 1;
                        loaded.consecutive_failures = 0;
                    }
                    continue;
                }
                Ok(Err(error)) => PluginFailure {
                    plugin_id: id.clone(),
                    stage: "event",
                    message: format!("事件 `{}` 回调失败：{error}", event.name),
                },
                Err(_) => PluginFailure {
                    plugin_id: id.clone(),
                    stage: "event",
                    message: format!("事件 `{}` 回调 panic（已隔离）", event.name),
                },
            };
            self.failures.push(failure.clone());
            new_failures.push(failure);

            // 连续失败计数；达到阈值则自动卸载（禁用），并记录 `disable` 失败。
            let threshold = self.failure_policy.max_consecutive_failures;
            let exceed = match self.loaded.iter_mut().find(|plugin| plugin.id == id) {
                Some(loaded) => {
                    loaded.consecutive_failures += 1;
                    threshold > 0 && loaded.consecutive_failures >= threshold
                }
                None => false,
            };
            if exceed {
                let unload_error = self.runtime.unload(&id).err();
                self.loaded.retain(|plugin| plugin.id != id);
                self.remove_commands_of(&id);
                let mut message = format!(
                    "连续事件失败达到阈值 {threshold}，已自动卸载（禁用）；可用 `plugin load` 或 `reload` 重试"
                );
                if let Some(error) = unload_error {
                    message.push_str(&format!("；卸载回调报错：{error}"));
                }
                let failure = PluginFailure {
                    plugin_id: id,
                    stage: "disable",
                    message,
                };
                self.failures.push(failure.clone());
                new_failures.push(failure);
            }
        }
        new_failures
    }

    /// `!!help` 的插件命令帮助行（含 `atlas.register_command` 注册的命令）。
    pub fn help_lines(&mut self) -> Vec<String> {
        self.refresh();
        let mut lines = Vec::new();
        let commands = self.registered_commands();
        if commands.is_empty() {
            lines.push(
                "插件命令帮助：当前没有插件注册的命令（`atlas.register_command*`）。".to_owned(),
            );
        } else {
            lines.push(
                "插件命令帮助（完整触发词，如 `!!pb`、`@foo`、`@@bar`；参数在触发词后按空白分隔）："
                    .to_owned(),
            );
            for command in commands {
                let level_name = PermissionLevel::from_u8(command.level)
                    .map(|level| level.name())
                    .unwrap_or("owner");
                let description = if command.description.trim().is_empty() {
                    "（无描述）".to_owned()
                } else {
                    command.description.clone()
                };
                let signature = match &command.usage {
                    Some(usage) => format!("{} {usage}", command.trigger),
                    None => command.trigger.clone(),
                };
                lines.push(format!(
                    "{signature}：{description}（需要 {level_name} ({})；插件 `{}`）",
                    command.level, command.plugin_id
                ));
            }
            lines.push("（插件命令不按调用者权限过滤；低权限执行会被拒绝）".to_owned());
        }
        if !self.loaded.is_empty() {
            let ids: Vec<&str> = self
                .loaded
                .iter()
                .map(|plugin| plugin.id.as_str())
                .collect();
            lines.push(format!("已加载插件：{}", ids.join(", ")));
        }
        // 插件失败（含命令注册被拒/执行失败）也纳入 `!!help`：至少给出阶段与摘要，详情看 `plugin info`。
        let failures = self.failures();
        if !failures.is_empty() {
            let command_count = failures
                .iter()
                .filter(|failure| failure.stage == "command")
                .count();
            if command_count > 0 {
                let mut plugin_ids: Vec<&str> = failures
                    .iter()
                    .filter(|failure| failure.stage == "command")
                    .map(|failure| failure.plugin_id.as_str())
                    .collect();
                plugin_ids.sort_unstable();
                plugin_ids.dedup();
                lines.push(format!(
                    "插件命令注册/执行失败：{command_count} 条（阶段 `command`；涉及插件：{}；用 `!!atlas plugin info <id>` 查看最近错误）",
                    plugin_ids.join(", ")
                ));
                if let Some(last) = failures
                    .iter()
                    .rev()
                    .find(|failure| failure.stage == "command")
                {
                    let summary: String = last.message.chars().take(120).collect();
                    lines.push(format!(
                        "最近命令失败：插件 `{}` [{}] {summary}",
                        last.plugin_id, last.stage
                    ));
                }
            }
            let other_count = failures.len() - command_count;
            if other_count > 0 {
                lines.push(format!(
                    "其他插件失败：{other_count} 条（阶段 event/load/permission 等；用 `!!atlas plugin info <id>` 查看）"
                ));
            }
        }
        lines
    }

    /// (已加载数量, 已安装数量)。
    pub fn counts(&mut self) -> (usize, usize) {
        self.refresh();
        (self.loaded.len(), self.installed.len())
    }
}

impl PluginControl for PluginHost {
    fn plugin_list(&mut self) -> PluginControlOutcome {
        self.list()
    }

    fn plugin_info(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.info(plugin_id)
    }

    fn plugin_load(&mut self, file_name: &str) -> PluginControlOutcome {
        self.load(file_name)
    }

    fn plugin_enable(&mut self, file_name: &str) -> PluginControlOutcome {
        self.enable(file_name)
    }

    fn plugin_reload(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.reload(plugin_id)
    }

    fn plugin_unload(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.unload(plugin_id)
    }

    fn plugin_disable(&mut self, plugin_id: &str) -> PluginControlOutcome {
        self.disable(plugin_id)
    }

    fn plugin_reloadall(&mut self) -> PluginControlOutcome {
        self.reload_all()
    }

    fn plugin_reload_changed(&mut self) -> PluginControlOutcome {
        self.reload_changed()
    }

    fn plugin_help(&mut self) -> Vec<String> {
        self.help_lines()
    }

    fn plugin_counts(&mut self) -> (usize, usize) {
        self.counts()
    }

    fn plugin_event_failures(&mut self) -> Vec<String> {
        self.event_failure_lines()
    }

    fn plugin_take_logs(&mut self) -> Vec<(String, i32, String)> {
        self.take_logs()
            .into_iter()
            .map(|line| (line.plugin_id, line.level, line.message))
            .collect()
    }

    fn plugin_commands(&mut self) -> Vec<PluginCommandInfo> {
        self.registered_commands()
    }

    fn plugin_execute_command(
        &mut self,
        name: &str,
        args: &str,
        source_level: u8,
        source: &str,
    ) -> Option<PluginControlOutcome> {
        self.execute_command(name, args, source_level, source)
    }

    fn plugin_suggest(&mut self, name: &str, args_prefix: &str) -> Vec<String> {
        self.suggest_args(name, args_prefix)
    }
}
