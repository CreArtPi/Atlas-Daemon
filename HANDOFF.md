# Atlas-Daemon / Atlas-MCDR 交接文档（面向接手 AI / 开发者）

> 更新时间：2026-12-20。读完本文 + `README.md` + `docs/USAGE.md` 即可接手；功能总览看 `docs/FEATURE_GUIDE.md`，插件开发细节看 `docs/PLUGIN_DEV.md`。
> 仓库代码名 Atlas-MCDR，GitHub 仓库 **Atlas-Daemon**（`https://github.com/CreArtPi/Atlas-Daemon`）。

## 0. 现状快照（接手先核对）

- 本地仓库：`D:\atlas-MCDR`；当前分支 `sdd/atlas-contract-and-requirements-patch`；最近提交：`be873d6`（命令系统改造）+ P0…P39 批次 + 开发者模式边界 + 节点自监控 + 远程限流 + 自治模式 + server/ 布局 + 异步监听器 + 文件接口 + Configuration Hub Phase 1/2 + 功能使用指南（`git log -1`；工作区干净，另有未跟踪的 `plugins/`、`skill/` 为用户本地素材，**不要提交**）。
- 远端：`main` 为快照提交（导入快照 + `HANDOFF.md` + P0/P1/P2/P3/P4/P5/P6 批次）；**本地 sha1 历史未上传**（原因见 §5）；以 `git log origin/main`/`target/push-sha256` 为准。
- 最新 Release：**`v0.1.0-alpha.1`**（Pre-release，资产 `atlas-daemon-v0.1.0-alpha.1-windows-x86_64.zip`，SHA-256 `cff09038…28de2`）。
- 测试：`cargo test --workspace` → **493 通过 / 0 失败**（core 98、link 67、plugin 104、plugin-sdk 2、cli 136 = 57 单元 + 79 集成、atlas-config 86 = 38 单元 + 48 集成）。
- 示例走查：`python examples\minimal-node\walkthrough.py` → `WALKTHROUGH OK`；spike harness、PLUGIN_DEV `greet_demo` 示例均已实测。
- 状态：**节点侧原型（Alpha）**，仅 Windows 完整实测；Linux/macOS 代码存在未实测；协议/ABI 可能变。
- **P39 Configuration Hub Phase 2（Minecraft Integration + 旧写路径收口）**：`discovery.rs`（server root/legacy/extra roots、排除、上限、组件检测/版本、确定性 ID）+ `minecraft.rs`（10 个内置 Schema：server.properties/ops/whitelist/banned/bukkit/spigot/paper/permission）；`atlas.permission` 注册（保护 ID/`config.permissions.*`）；`ConfigService` 新增 `discover`/`watch_tick`/`apply_text`/`reload`/`apply`/`mark_applied`/`update_runtime_snapshot`；`run` 主循环 watcher（`config_hub.watch.*`）与 `atlas.runtime` 刷新；`atlas-core::hub::ConfigHubBridge` + CLI `hub_bridge.rs`（`QueueAuditSink`）：`config.yml` 默认键补齐、`!!atlas reload config`、`!!atlas permission`、插件 `permission_set`、`perm.apply@v1` 经 ConfigService（保留消息/权限语义/`PermissionMeta`）；`atlas.config.*` 加入 `ATLAS_EVENTS`（12）并接入 `run` EventBus/打印（插件按 `config.watch` 门控，Phase 2 不可声明）；CLI `config discover`/`reload`/`apply [--restart]`；`config.yml` 新增 `config_hub.discovery/watch/reload` 默认段；测试 +45（atlas-config 82→86、CLI 133→136；合计 493）；`docs/CONFIG_HUB.md` Phase 2 章节。**未实现**：WASM Host API/API 1.1/新权限与 grants/旧 9 配置 API 委托/`config.watch` 事件投递、远程协议、Mod/Plugin Provider/组件专用适配器/模板/多节点/多文件事务/运行时写。
- **P38 Configuration Hub Phase 1（Config Core + CLI）**：新增独立 crate `crates/atlas-config`（`ConfigService`、`ConfigId/ConfigEntry`、YAML/JSON/TOML/Properties Provider + Runtime/Custom 接口、Schema/校验、权限判定 Principal/grants/保护 ID/secret/RemoteConfigPolicy、revision/历史/备份/回滚、原子写/锁/外部修改、脱敏/审计 sink、`ConfigHubOptions`）；`atlas-cli config list|describe|get|set|patch|validate|diff|history|backup|rollback`（只调 ConfigService；`--dry-run`/`--expected-revision`/`--output json`；审计接 `AuditLog`）；`atlas.node`/`atlas.node_settings`/`atlas.runtime` 内置注册；`config.yml` 新增默认 `config_hub` 段（`schema_version` 保持 1）；`docs/CONFIG_HUB.md`；测试 +46（atlas-config 44 + CLI e2e 2；合计 448）。Phase 2–5（Minecraft 发现/Watcher/Reload/旧写路径收口、WASM Host API、远程协议、生态适配器）未实施。
- **P37 受限目录文件接口（FR-XS-12 M1 + FR-XS-25 文件限流）**：新增 `crates/atlas-cli/src/file_interface.rs`（`FileInterfaceOptions`、`resolve_path` 白名单规范化、`classify_sensitivity`、`execute_read/write`、`UploadManager`、`describe_payload_target`）；`config.yml` `file_interface.*` 默认写入默认配置（`allowed_roots: []` 默认全部拒绝）；`LinkOptions.file_capabilities` + `node_capabilities()`：仅启用且白名单有效时上报 `file.read@1`/`file.write@1`/`file.upload@1`；`InboundAction::FileRead/FileWrite/FileUpload`（`file.read/write/upload@v1`）；`query.answer@v1`（`component=file`，`kind=file_list|file_read`）与 `node.result@v1`（`component=file`）回执；原子写（`.atlas-write-*` + `sync_all` + `rename`）与分片上传（`.atlas-upload-<id>.part` + 顺序校验 + `finish` 原子替换 + 超时/中止清理）；敏感分级（secret 拒绝 / sensitive 标记）；`remote_limits` 复用（文件请求超限 `NP.limit.*`、审计 denied、读回 query.answer 失败）；文件请求只记一条最终审计（`remote.file.read|write|upload`，`ok|error|denied`，不记 accepted）；`audit::describe_inbound` 增加文件动作；e2e 覆盖读/列目录/写/分片上传/越权/敏感/默认拒绝/限流/审计 verify；测试 +9（file_interface 单元 5 + CLI e2e 3 + link 能力单测 1；合计 402：core 98、link 67、plugin 104、sdk 2、cli 131 = 57 单元 + 74 集成）。
- **P36 异步事件监听器（FR-EVT-06 事件层）**：`event.rs` 新增 `ListenerEntry.is_async`、`register_async`/`register_fallback_async`/`async_listener_count`、`async_errors` 共享错误；`dispatch` 对阻塞型事件自动等待、`dispatch_blocking` 强制等待（按优先级逐一 join；修改/取消可见；panic 隔离计入 failed）；非阻塞事件异步监听器 fire-and-forget（`async_pending`；panic 后台记录）；`DispatchReport` 新增 `async_started`/`async_awaited`/`async_pending`；`pending_errors()->Vec`、`take_errors` 合并异步错误；原生插件仍同步、阻塞型事件仍只走 gate；测试 `tests/event.rs` +5（core 98）；FR-XS-25 文件接口限流已随 P37 落地（见 P37 摘要/附录）。
- **P35 服务端目录分离**：`<workdir>/server/` 为 Minecraft 服务端工作目录；`init` 创建（幂等/不覆盖/冲突报错/Unix 尽量 0755），只建目录不下载/不改 eula；新 `config.yml` 默认 `working_directory: server`（相对 `<workdir>`）+ 示例启动命令注释 `java -Xmx2G -jar server.jar nogui`（`server_start_command` 仍空）；`Layout::server_dir()`；`NodeError::Layout`；`fill_config_defaults` 保证旧配置缺失 `working_directory` 不被补成 `server`（`NodeRuntime::load` 与 `!!atlas reload config` 共用），空/缺失保持继承 cwd；`run`/`cmd` 共用 `NodeRuntime::server_process_config()`（相对 workdir、绝对不变）；`init` 输出加 `server:`；`server/` 不进插件扫描/data 配额/`storage prune --data-orphans`/upgrade 备份清理；`logs/`/`audit`/`plugins/`/`data/`/`.atlas/` 位置不变；`examples/minimal-node` 与 walkthrough 改用 `server/`。
- **P34 自治模式（FR-XS-23 节点侧）**：`config.yml` `autonomy.*`（enabled 默认 true；offline_downgrade_seconds 300；heartbeat interval/degraded/offline 10/30/90 → `LinkOptions.heartbeat`）；不可达（非 online）累计超阈值 → `[MCDR] …进入自治模式` + 指标 `atlas_autonomy_mode`/`atlas_autonomy_offline_seconds`；恢复 online 退出；`[autonomy] 心跳降级/离线` 日志；`PendingPermissions` 仅保留最新 `perm.apply@v1`，写入失败约 500ms 重试补写，成功回报 `perm.written@v1`，整表覆盖→撤销优先；远程积压用 `remote_limits`、跨服/日志缓冲用 outbox/日志队列；测试 `autonomy` 单元（4）、CLI e2e `run_autonomy_mode_enters_after_unreachable_threshold` / `run_perm_apply_latest_snapshot_wins_and_revokes`；`metrics` 渲染测试补充指标。
- **P33 远程指令滥用防护（FR-XS-25）**：`config.yml` `remote_limits.*`（enabled 默认 true；rate 20/s、burst 40、max_concurrent 32；0=关闭对应限制）；按来源（当前 `module`）令牌桶限速 + 并发上限（当前动作 + 队列待执行）；超限不执行：审计 `denied`、`[MCDR] 远程指令被拒绝：...`、`node.result@v1` 失败（`NP.limit.rate_limited`/`NP.limit.concurrency_exceeded`，`source.component=limit`）；`link.rs` 增加 `pending_actions` 计数；`remote_limits.rs`；测试 `remote_limits` 单元（3）、CLI e2e `run_remote_rate_limit_rejects_and_audits` / `run_remote_concurrency_limit_rejects_and_audits`。
- **P32 节点自监控（FR-CAP-04）**：`config.yml` `self_monitor.*`（默认启用；interval 10s、memory 512MB、handles 4096、disk 2048MB、queue 800；0=关闭）；采样 `memory_rss_bytes`/`handle_count`/`disk_used_bytes`/`log_report_queue_depth`/`link_outbox_depth`（沿用 FR-MGR-02 资源字段）；超阈值写控制台 + `logs/MCDR.log`（`[self-monitor] 资源超阈值：...`）并上报 `node.resources@v1`（P2，可丢弃；`idempotency_key=node.resources:<event_id>`；字段+`exceeded`+`summary`+`sampled_at`+`node_pid`）；新增 `self_monitor.rs`、link `ResourceReport` 通道/信封；测试 `self_monitor` 单元（3）、`link` 信封单元（1）、CLI e2e `run_self_monitor_logs_and_reports_resources_when_exceeded`；既有链路测试允许列表加 `node.resources@v1`。
- **P31 开发者模式边界**：明确并测试开发者模式**只控制开发工具/调试口可用性**：不授予 admin/owner、不改变 `--as-player` 判定（`!!atlas` 仍需 admin、不能自提权）；不降低安全（`signature_policy: enforce` 仍拒绝未签名插件；调试口无/错 token 仍 401、缺 token/非回环仍拒绝启动）；实现上权限/签名/鉴权/审计路径不读取 `developer_mode`。新增 e2e `developer_mode_grants_no_privileges_and_keeps_signature_policy` 并扩展 `developer_mode_gates_debug_http_interface`；`developer.rs` 与默认配置注释注明边界。
- **P30 开发者模式**：`developer_mode`（默认 false；`config.yml` / `--developer-mode` / `ATLAS_DEVELOPER_MODE=1`）；关闭时隐藏并禁用 `debug_http_*` 调试口、`plugin pack|sign|validate`、`migrate scan|precheck`（usage 不列出、调用退出 2；调试口配置后 `run` 退出 1）；运维/安全命令保留；`init` 默认配置含 `developer_mode: false`；测试 `developer.rs` 单元（2）、CLI e2e（2）；既有开发工具测试与 walkthrough 加 `--developer-mode`；`upgrade plan` 验证步骤改用 `upgrade check`。
- **P29 迁移预检修复（`migrate`）**：`atlas.now_ms`（P0 时钟导入）此前漏登记于 `KNOWN_HOST_IMPORTS`（54 项），会被 `migrate scan` 误报 `未映射 API`（high）并连带 `upgrade check` block；现补入为 55 项；新增 `scan_recognizes_now_ms_as_known_host_import` 回归测试；同步 README/USAGE 的已知导入数与测试计数。
- **P28 原生插件 API 版本化（FR-EVO-05）**（USAGE §5.2 / §11.32、PLUGIN_DEV §13）：`PLUGIN_API_*`/`PLUGIN_API_VERSION="1.0"`、SDK `ATLAS_PLUGIN_API_VERSION`；manifest `api_version`（缺失=1.0）；兼容校验（同主版本且 minor ≤ 宿主；否则加载失败；`migrate scan` 报 high）；弃用登记 `DEPRECATED_HOST_IMPORTS`（`register_command`/`set_command_args`，1.0 弃用/2.0 移除）与加载时 warn 告警；模板/示例 manifest 加 `api_version`；测试 `p28_features.rs`（2）、`migrate` 单元（1）；`wasm_command_args_registration` 过滤弃用日志。
- **P27 健康与就绪探针（FR-OPS-07）**（USAGE §3.1 / §11.31）：`health_enabled`（默认 false）、`health_bind`（默认 `127.0.0.1:18767`，仅回环，独立端口）；`GET /healthz`（存活 200）与 `GET /readyz`（就绪 200/503，含 server_running/server_pid/plugins；退出流程 503）；无鉴权、无 CORS/HTML/写操作；主循环刷新；测试 `health.rs` 单元（2）、CLI e2e `run_health_and_readiness_probes`。
- **P26 链路追踪标识（FR-OPS-08）**（USAGE §11.30）：`event.bridge@v1` 可选 `trace_id`（`[A-Za-z0-9_.:-]`、≤64；无效忽略并告警）；节点日志 `[bridge] <msg> (trace_id=<id>)`（缺省 `event_id`）；审计条目可选 `trace_id`（非空才写入，历史哈希兼容；CSV 新列；`audit verify` 覆盖）；远程动作 trace=跨服载荷 trace/其余 `event_id`；`link::normalize_trace_id`；测试 `audit` 单元 +1、`link` 单元 +1。
- **P25 升级路径与升级前自检（FR-EVO-01）**（USAGE §11.29）：`atlas-cli upgrade check|plan|backup|rollback`（不自动升级/替换进程）；check 覆盖配置 schema/插件兼容性（复用 FR-EVO-03）/协议版本（1.0，`--target-protocol`）/布局；block→退出 1，`--strict` 下 warn→1；plan 输出步骤、回滚与清理清单；backup/rollback 支持 `--with-plugins` 与 `backup.json`（配置原子恢复；插件先保留 `plugins.before-rollback.<ts>`）；测试 `upgrade.rs` 单元（3）、CLI e2e `upgrade_check_backup_plan_and_rollback`。
- **P24 配置 schema 版本与迁移（FR-EVO-02）**（USAGE §11.28）：`config.yml`/`.atlas/node.yml` 顶层 `schema_version`（当前 1；缺失=0）；`NodeRuntime::load` 自动迁移（v0→v1），迁移前备份 `<file>.bak.<ts>` + 临时文件原子替换；失败保留原文件并清理；高于当前版本拒绝；新增 `atlas-cli migrate config [--dir] [--dry-run]`；`init` 模板与示例配置含 `schema_version: 1`；测试 `migration.rs` 单元（3）、CLI e2e `migrate_config_legacy_dry_run_apply_and_auto_on_run`。
- **P23 审计日志（FR-SEC-01）**（USAGE §3.1 / §11.27）：`logs/audit.log` JSONL + SHA-256 哈希链；字段 ts/source/actor/principal/action/target/result/event_id/seq/prev_hash/hash；`run` 审计控制台命令与远程动作（受理 accepted；actor=module、principal=atlas:module）、`cmd` 审计一次性命令；写入失败仅告警不阻塞；轮转（`audit_max_file_bytes`）+ 保留期（`audit_retention_days`）+ 锚点；`atlas-cli audit tail|verify|export`；测试 `audit.rs` 单元（3）、CLI e2e `run_audit_log_verify_export_and_tamper`。
- **P22 指标导出（FR-OPS-06）**（USAGE §3.1 / §11.26）：`metrics_enabled`/`metrics_bind`/`metrics_token`/`metrics_token_file`；Prometheus `GET /metrics`（默认关闭；非回环需 token）；队列深度、事件延迟 p50/p90/p99、插件回调耗时、trap/重建/失败、日志吞吐、链路状态/重连/outbox；与日志上报独立；测试 `metrics.rs` 单元（2）、`event.rs` 延迟单元（1）、`p22_features.rs`（1）、CLI e2e `run_metrics_prometheus_endpoint`。
- **P21 节点调试口（FR-XS-14）**（USAGE §3.1 / §11.25）：`debug_http_enabled`/`debug_http_bind`/`debug_http_token`/`debug_http_token_file`；仅回环绑定、显式 token、常量时间比较；只读 `GET /health` `/status` `/plugins` `/failures`；主循环刷新快照；无 HTML/CORS/写操作；测试 `debug_http.rs` 单元（2）、CLI e2e `run_debug_http_loopback_auth_and_status`。
- **P20 迁移预检（FR-EVO-03）**（USAGE §11.24、PLUGIN_DEV §13）：`atlas-cli migrate scan [--dir] [--plugins] [--output] [--strict]`；静态扫描原生/Python 插件，报告缺失依赖、未映射 `atlas.*` 导入（54 项已知表）、旧 ABI、未签名、`.disabled` 与 Python MCDR API；不加载插件/不启动服务端；`--strict` high→退出 1；测试 `migrate.rs` 单元（2）、CLI e2e `migrate_scan_report_strict_and_output_file`。
- **P19 磁盘配额与清理（FR-CAP-03）**（USAGE §3.1 / §11.23、PLUGIN_DEV §13）：`config.yml` 增 `plugin_data_quota_mb`/`cache_quota_mb`/`cache_max_age_seconds`/`cache_cleanup_on_start`；单插件 `data/<id>/` 总配额在 `file_write`/`store_set_json` 写前检查（超限 `-5`）；`.atlas/cache/`（含 `repo/` 预留）按年龄+mtime 最旧优先清理（启动时与 `storage prune`）；新增 `atlas-cli storage stats|prune [--data-orphans]`；测试 `p19_features.rs`（1）、`storage.rs` 单元（2）、CLI e2e（2）。
- **P18 签名信任根配置与吊销列表拉取/缓存（FR-PLG-16）**（USAGE §5.5 / §11.22、PLUGIN_DEV §10.3）：`config.yml` 新增 `signature_policy`/`trust_file`/`revocation_file`/`trust_cache_ttl_seconds`；CLI 新增 `--revocation`/`--trust-cache-ttl`（`--trust` 支持 URL）；URL 经 curl 拉取并缓存到 `.atlas/cache/`（TTL、失效回退、告警）；信任+吊销合并；`plugin validate` 支持 `--revocation`/`--cache-dir`/`--trust-cache-ttl`；测试 `signature.rs` +3、CLI e2e `run_signature_config_policy_and_trust_file`。
- **P17 manifest 沙箱配额（FR-PLG-15）**（USAGE §5.2 / §11.21、PLUGIN_DEV §4.3/§8.4）：manifest 新增 `limits`（memory_bytes/fuel_per_call/epoch_deadline_ticks/max_wasm_stack_bytes/max_handles/max_instances；只能收紧、超过宿主上限拒绝加载、0/未知字段拒绝）；生效配额按插件保存（`WasmRuntime::effective_config`）；句柄/fuel 超限被拒绝或 trap 并记录；`max_instances` 宿主上限 1；测试 `p17_features.rs`（3）、夹具 `p17_limits`/`p17_loop`。
- **P16 系统信息（`sysinfo` 库）**（USAGE §5.3.2 / §11.20、PLUGIN_DEV §8.4）：`atlas-plugin` 引入 `sysinfo = 0.31.4`（`system` 特性）；`atlas.sysinfo` + 权限 `system.read`（`KNOWN_PERMISSIONS` 18 项）；JSON：host/cpu（约 100ms 采样）/memory/uptime_seconds/load_average/processes/node；SDK `sysinfo()`；测试 `p16_features.rs`（2）、CLI e2e `run_sysinfo_host_api`、夹具 `p16_sysinfo.wat`。
- **P15 CBOR 结构化载荷**（USAGE §5.3.2 / §11.19、PLUGIN_DEV §8.4）：`EventPayload::Cbor`；`cbor_from_json`/`cbor_to_json`（JSON 子集 ↔ CBOR；≤8192）；`emit_event_cbor`（`event.listen`；须先 `register_event`）；字段 `kind=cbor`/`cbor.hex`/`cbor.byte_length`；CBOR 模块从 `atlas-link` 迁至 `atlas-core::cbor`（link re-export 兼容，link 新增 core 依赖）；SDK `EventPayload::Cbor` + 包装；测试 `p15_features.rs`（2）、CLI e2e `run_cbor_custom_event_payload`、夹具 `p15_cbor`/`p15_reader`。
- **P14 SDK 模板工程**（USAGE §5.3.2 / §11.17–§11.18、PLUGIN_DEV §8.4）：`examples/plugin-template/`（Rust SDK 模板；wasm32 `cargo check` 通过）；修复 SDK `PermissionLevel::as_u8`；玩家处置按需求文档（FR-EVT-07/架构 §7.1）不实现，不提供 `player_action`/`player.manage`。
- **P11–P13 批次**（USAGE §5.3.2 / §11.14–§11.16、PLUGIN_DEV §8.4）：P11 后台异步 HTTP（`http_request_async` → `atlas.http_response` 直接投递；`service_background`）；P12 HTTPS（经系统 curl，`http_allowed_hosts` 仍生效）与沙箱外文件（`file_*_external` + `files.external`，`file_allowed_roots`，`KNOWN_PERMISSIONS` 17 项）；P13 库插件（可仅导出 `atlas_on_load`+`atlas_on_rpc`；依赖加载；`reload_changed`/`reload` 热重载重新导出）；测试 `p11_features`（2）、`p12_features`（2）、`p13_features`（2）、CLI e2e `run_async_http_delivers_response_event`、`run_library_plugin_rpc_and_hot_reload`；夹具 `p13_lib`/`p13_lib_v2`/`p13_client`。
- **P10 插件间 RPC**（USAGE §5.3.2 / §11.13、PLUGIN_DEV §8.4）：`rpc_export`/`call_plugin`/`atlas_on_rpc`/`atlas.rpc_reply` 直接投递；新权限 `rpc.call`/`rpc.export`（`KNOWN_PERMISSIONS` 16 项）；控制循环 `service_rpc`（单轮 ≤32）；目标缺失/未导出/失败错误回复；`rpc_methods` 加载/重载重置；SDK `rpc_export`/`call_plugin`/`atlas_on_rpc!`；夹具 `p10_calc`/`p10_client`、`p10_features.rs`（3）、CLI e2e `run_plugin_rpc_call_and_reply`。
- **P9 HTTP API**（USAGE §5.3.2 / §11.12、PLUGIN_DEV §8.4）：`atlas.http_request`（新权限 `http.request`，`KNOWN_PERMISSIONS` 14 项；仅明文 `http://`；主机允许列表 `http_allowed_hosts`（`config.yml`，默认空=全拒；`run`/`cmd` 注入）；同步阻塞 5s；请求 ≤64 KiB、响应 ≤256 KiB；响应 JSON；错误码 `-2/-3/-4/-5/-6`）；夹具/测试 `p9_features.rs`（2：本地一次性 HTTP 服务、缺权限与允许列表）、CLI e2e `cmd_http_allowed_hosts_from_config`。
- **P8 事件修改/全局取消**（USAGE §5.3.2 / §11.11、PLUGIN_DEV §7/§8.4）：插件转发/兜底优先级 2000→500（先于默认 1000 内置监听器）；新导入 `event_set_payload`/`event_set_info_message`（`event.listen`；生效载荷覆盖）；`event_cancel` 升级全局取消（`Event::cancel`、`EventBus` 提前停止、`DispatchReport.cancelled`）；CLI 打印/日志采集/插件事件读取 `effective_payload`；夹具 `p8_modify`/`p8_payload`/`p8_cancel`、`p8_features.rs`（3）、CLI e2e 2、core 测试 1。
- **P7 失败策略增强**（USAGE §5.3.2 / §11.10、PLUGIN_DEV §9.2）：`FailurePolicy` 新增 `window_ms`、`backoff_ms`（默认 0）；时间窗（宿主 `now_ms`）与自动禁用退避（`auto_disabled_until`、`try_load` 拒绝期内重载、`plugin info` 显示 `退避剩余`）；新增 host 测试 `failure_window_resets_count_outside_window`、`auto_disabled_plugin_respects_backoff_before_reload`。
- **P6 批次（权限变更事件）**（USAGE §5.3.2 / §11.9、PLUGIN_DEV §8.4）：`atlas.permission_changed`（`ATLAS_EVENTS` +1；`EventPayload::Text` JSON `{"default_level","default_changed","players":[{"name","level"}]}`）；`PluginHost::set_permissions` 对比旧/新快照排队、`prime_permissions` 初始不触发；控制循环 `drain_plugin_actions` 派发（≤32 条；`run` 派发、`cmd` 不派发）；`PluginControl::plugin_take_permission_events`；夹具 `p6_permission.wat`、`p6_features.rs`（1）、CLI e2e `run_emits_permission_changed_event`；`shared::attach_to_bus` 监听器数 +1（12 内置 + 2 自有）。
- **P5 原生能力批次**（USAGE §5.3.2 / §11.8、PLUGIN_DEV §8.4）：玩家信息 `atlas.player_info(name)` → `{"name","uuid","online"}`（无权限）；`RuntimeSnapshot.player_uuids` 由 CLI 主循环每 ≤1s 从 `<server_cwd>/usercache.json` 刷新；在线状态复用快照；夹具 `p5_player.wat`、`p5_features.rs`（1）、CLI e2e `run_player_info_reads_usercache_and_online_list`。
- **P4 原生能力批次**（USAGE §5.3.2 / §11.7、PLUGIN_DEV §8.4）：插件沙箱文件 API `atlas.file_write`/`file_read`/`file_delete`/`file_list`（新权限 `files.read`/`files.write`，`KNOWN_PERMISSIONS` 13 项；根目录 `<node>/data/<plugin_id>/files/`；相对路径校验；单文件 ≤1 MiB、≤512 文件、总量 ≤8 MiB；`file_list` JSON）；夹具 `p4_files.wat`/`p4_files_bad.wat`、`p4_features.rs`（3）、CLI e2e `cmd_writes_plugin_sandbox_files`。
- **P3 原生能力批次**（USAGE §5.3.2 / §11.6、PLUGIN_DEV §8.4）：自定义事件注册/派发（`atlas.register_event`/`emit_event`，需 `event.listen`；`EventPayload::Text`；未注册/内置/保留前缀记 `event` 失败；单回调 ≤32、单轮 ≤64）；`EventBus::register_fallback` 自定义事件兜底监听（内置事件不走兜底；`SharedPluginHost::attach_to_bus` 与 CLI 打印注册兜底；`unregister_owner` 数量 +1）；CLI `cmd` 不派发自定义事件；夹具 `p3_events.wat`/`p3_events_bad.wat`、`p3_features.rs`（3）、CLI e2e `run_custom_events_dispatch_through_bus`、core fallback 测试。
- **P2 原生能力批次**（USAGE §5.3.2 / §11.5、PLUGIN_DEV §8.4）：插件私有 KV 存储 `atlas.store_get_json`/`store_set_json`/`store_delete`/`store_keys`（新权限 `storage.read`/`storage.write`，`KNOWN_PERMISSIONS` 11 项；落盘 `<node>/data/<plugin_id>/store.json`；≤256 键、单值 ≤64 KiB、总量 ≤1 MiB；`-5` 配额）；CLI `run`/`cmd` 注入 `data/`；夹具 `p2_store.wat`、`p2_features.rs`、CLI e2e `cmd_creates_plugin_kv_store_under_data_dir`。
- **P1 原生能力批次**（USAGE §5.3.2 / §11.4、PLUGIN_DEV §8.4）：周期性定时任务（`atlas.schedule_every` + `atlas.cancel`，复用 `atlas_on_timer`）、运行时快照（`atlas.server_status` / `atlas.online_players`，`run` 每轮同步）、事件时间（`atlas.event_time_ms`）、生命周期事件派发（`mcdr.plugin_loaded`/`mcdr.plugin_unloaded`/`mcdr.mcdr_start`）。夹具 `{p1_repeat,p1_info,event_logger,minimal_listener}.wat`、`p1_features.rs`、CLI e2e `run_dispatches_mcdr_start_lifecycle_and_runtime_snapshot`。
- **P0 原生能力批次**（USAGE §5.3.2 / §11.3、PLUGIN_DEV §8.4）：时钟 `now_ms`、`server_write`、`permission_set`、一次性定时任务（`schedule`/`cancel` + `atlas_on_timer`）、动态补全（`atlas_on_complete`）、事件取消（`event_cancel`）与阻塞型事件裁决（`atlas_on_gate` + 新权限 `gate.decide`）、配置 JSON（`config_get_json`/`config_set_json`/`config_remove`）、失败记录持久化（`.atlas/state/plugin-failures.log`，≤200 条）。新增权限 `permission.write`、`gate.decide`（`KNOWN_PERMISSIONS` 9 项）；旧 ABI/旧插件不受影响。

## 1. 项目是什么 / 架构一图流

MCDR 2.16.x 兼容的 Minecraft 服务端托管节点（Rust），目标逐步替代 MCDR Python 侧，并与管理模块通过 `--link` 通信。

```
atlas-cli (init/run/cmd/plugin pack|sign|validate)
  ├─ atlas-core   进程接管、日志解析、事件总线、权限(0-4)、配置、命令树、NodeRuntime、NodeController（控制循环）
  ├─ atlas-plugin WASM 执行器(wasmtime 51)、宿主(PluginHost: 生命周期/命令/权限/订阅/失败策略)、manifest、打包、签名
  ├─ atlas-plugin-sdk  Rust 薄封装（atlas_on_* 宏 + register_command(prefix,...) 等）
  ├─ atlas-link   节点↔模块协议：帧/CBOR、握手/会话、心跳、outbox、gate、ULID、错误码、client
  └─ atlas-python-compat  Python 兼容面（少量）
spike/   历史实验（proc-parse 日志解析基准、wasm-host 宿主基准、rust-plugin SDK 示例 + harness）
examples/minimal-node/  最小可运行示例（WAT 插件 + 假服务端 + walkthrough.py）
docs/    FEATURE_GUIDE.md（全部功能使用指南）、USAGE.md（使用/ABI/迁移）、PLUGIN_DEV.md（插件开发）、atlas/（需求/架构工作副本，历史，未同步线上）
```

数据流：服务端 stdout → `NodeRuntime` 日志解析 → 事件总线（内置 `mcdr.*` + `atlas.bridge_message`）→ 插件 `atlas_on_event` / 模块 `log.entry@v1`。控制台 stdin / 玩家聊天 → `NodeController::handle_input` → 命令匹配（`!!atlas`/`!!help`/插件触发词/转发）→ `BuiltinCommands::execute_with_plugins`。
模块 `--link`：`console.command`（直写 stdin，不走命令匹配）、`console.server`/`console.reload`（→ `!!atlas server/reload`）、`query.request`、`perm.apply`、`log.entry`、`node.error`、`node.status`、`player.observe`、`event.bridge`，统一 `node.result@v1` 失败回报。

## 2. 常用命令（Windows PowerShell，仓库根）

```powershell
cargo fmt --all
cargo test --workspace                      # 当前 493 通过
cargo build -p atlas-cli                    # target\debug\atlas-cli.exe
cargo build --release -p atlas-cli          # 发布用
python examples\minimal-node\walkthrough.py # 示例端到端，应输出 WALKTHROUGH OK
cargo test -p atlas-core --test builtin     # 单测
cargo run --manifest-path spike\rust-plugin\Cargo.toml -p atlas-rust-plugin-harness -- spike\rust-plugin\target\wasm32-unknown-unknown\release\atlas_rust_plugin.wasm
```

- 计数：`(cargo test --workspace 2>&1 | Select-String 'test result: ok\. (\d+) passed' | % { [int]$_.Matches[0].Groups[1].Value } | Measure-Object -Sum).Sum`
- 临时目录用 `target/test-tmp`（系统 temp 在沙箱下可能 PermissionDenied）。
- `examples/minimal-node` 的 `plugin.wasm` 由 WAT 生成：`cargo run -p atlas-plugin --example wat2wasm -- examples/minimal-node/plugins/demo/plugin.wat examples/minimal-node/plugins/demo/plugin.wasm`（仅注释变化时二进制不变）。

## 3. 不变量与设计决策（改代码前必读）

**命名**
- Atlas 自有用 `atlas`；仅 MCDR 2.16.x 兼容面保留 `mcdr`：内置事件 `mcdr.*`、输出前缀 `[MCDR]`、`config.yml`/`permission.yml`、产品名。
- 插件事件名 `atlas.bridge_message`；host API 全为 `atlas.*`。

**命令系统（本轮 `be873d6` 改造，重点）**
- 内置根 `!!atlas`（旧 `!!MCDR` 停用，无兼容开关；`!!MCDR`/`!!mcdr`/`!!MCDRfoo`/`!!MCDR status` → `[MCDR] 未知命令：…（输入 !!help 查看帮助）`）。
- `!!atlas`（后接空白/结尾）**只走内置树**，后续 token 永不进插件表；`!!atlas pb` 不执行插件 `!!pb`。非 admin 仍先命中根 admin 门（`权限不足：需要 admin (3) 权限`）；admin/控制台报 `未知子命令或参数`。
- `!!help` / `!!help ...`：不要求 admin；不按调用者权限过滤；列出总览 + 插件命令完整触发词/用法/等级/插件 id + 失败摘要（`插件命令注册/执行失败：N 条…`、`最近命令失败：…`）。
- 插件命令：完整触发词 = `prefix + name`（`!!pb`、`!!here`、`@foo`、`@@bar`）；按首个空白切 trigger/args，**大小写敏感、整词精确**；参数是触发词后原始文本；参数规格/数量校验、权限按 trigger。匹配顺序：`!!help` → `!!atlas` 内置 → 插件表 → 未命中时命令意图行（`!!`/`@` 开头、已注册非字母数字前缀、首个 token 命中已注册 trigger）给未知提示 → 否则 `NotBuiltin`（控制台转发 stdin；玩家聊天忽略）。
- 注册：`register_command_with_prefix(prefix,name,desc,level)`、`set_command_args_with_prefix(prefix,name,spec)`；**旧 ABI 保留**：`register_command(name,desc,level)`/`set_command_args(name,spec)` 默认前缀 `!!`（`hello` → `!!hello`，不再挂 `!!atlas`）。
- 校验：prefix 1–16 字节、非空、无空白/控制字符；name `[a-z][a-z0-9_]*` 1–32；trigger ≤64；重名按完整触发词（`@foo`/`@@foo`、`!!pb`/`@@bar` 不冲突）。保留命名空间：`!!atlas*`、旧根 `!!MCDR`（**不分大小写**，`!!MCDR*`/`!!mcdr*`）、精确 `!!help`；`!!` 下其它内置顶层名（`status` 等）**不再保留**。注册失败记 `stage="command"`，`!!help`/`plugin info` 可见。
- 回调：`atlas_on_command` 的 `name` 句柄 / SDK `Command.name` = **完整触发词**；`args` 为触发词后原文。
- 补全：`suggest_with_plugins`：`!!`→`!!atlas`+插件 trigger；`@`→`@foo`/`@@bar`；`@@`→`@@bar`；`!!atlas ` 只补内置；触发词后→参数候选（仅 spec 候选）。
- `atlas-cli cmd` **不加载插件**：只执行内置/`!!help`；插件命令需 `run`；`cmd` 中 `!!pb` 按未知命令提示（退出码 1），非命令意图行退出码 2。`cmd_builtin` 报错文案已同步。
- 模块动作：`console.server@v1` → `!!atlas server <action>`；`console.reload@v1` → `!!atlas reload <target>`；`console.command@v1` 原样写 stdin。`run_builtin_command` 对 `NotBuiltin` 返回 `[MCDR] 未知命令：…（输入 !!help 查看帮助）`。

**插件宿主 / ABI**
- 沙箱：core WASM、无 WASI、每插件独立 `Store`/`Instance`/线性内存/句柄表；无文件/网络/进程/环境变量/时钟；只可调 `atlas.*` 导入；权限+配额（内存 64 MiB、fuel 50M/回调、epoch 5ms+4、栈 512 KiB、句柄 64）。
- 权限：`event.listen`、`command.register`、`config.read/write`、`storage.read/write`、`files.read/write/external`、`http.request`、`rpc.call`/`rpc.export`、`system.read`、`permission.read/write`、`server.write`、`task.spawn`、`gate.decide`（18 项均已生效）；违规记 `stage="permission"`，不自动禁用；命令/事件失败按阶段记录，事件连续失败默认 3 次自动禁用；卸载/禁用/重载清理命令。
- 签名：`.atlas` v2 Ed25519，本地 `trust.txt`，策略 `off|warn|enforce`（默认 `warn`）。
- `PluginHost` 实现 `PluginControl`；命令表键为 trigger；`PluginCommandInfo{prefix,name,trigger,description,level,plugin_id,usage}`；`CommandRegistration`/`CommandArgsUpdate` 含 `prefix`。
- P0 已补：时钟 `now_ms`、`server.write`、`permission.write`、一次性定时任务、动态补全、事件取消（仅后续插件）/gate 裁决、配置 JSON/删除、失败持久化（≤200 条，无时间戳/查询 API）。
- 仍缺：剩余（按需求文档）：FR-EVT-06 Python async def 映射（事件层异步监听器已落地 P36；Python 运行时 FR-HOST-02/FR-PLG-12 未实现）；FR-HOST-02/FR-PLG-12 Python 运行时与两类插件互操作；FR-XS-23 模块侧自治配合（节点侧自治模式已落地 P34；模块侧权限变更排队/跨服消息最终一致性不在本仓库）；`preference` 子命令与 Python 兼容；按需求文档（FR-EVT-07/架构 §7.1）不实现玩家处置；大 payload 现经句柄传递（满足 FR-PLG-09/AC-PLG-11，未用共享内存）。

**其他**
- 事件总线有优先级/阻塞/异常隔离/owner 注销；阻塞型 gate 由 `atlas-link` 裁决（`mcdr.server_start_pre`/`mcdr.server_stop`/`mcdr.mcdr_stop`）。
- 权限 0–4 guest/user/helper/admin/owner；控制台 owner；`permission.yml` 支持 `# atlas-derived` 元数据；`perm.apply@v1` 落地后需 `reload permission` 生效。
- 本地日志 `logs/MCDR.log`；插件失败记录仅内存（重启丢失）。
- 测试基线 493，改动后必须保持 `cargo fmt --all` + 全量测试 + walkthrough；改文档示例时同步 `docs/PLUGIN_DEV.md` 的实测输出。

## 4. 环境与操作约束（重要，避免重复踩坑）

- **Windows PowerShell 5.1，无 bash**；Python 可用。内联 Python 引号/反引号（`` ` ``）极易被 PowerShell 转义破坏 → 把脚本写到 `.superpowers/sdd/2026-12-15-atlas-contract-and-requirements-patch/scripts/`（gitignore）再执行；含反引号的中文文本不要放进 PowerShell 双引号字符串。
- 工具偶发 `Auto review ... TRANSPORT/ABORTED` → 重试同一调用即可。
- 沙箱下系统临时目录可能 `PermissionDenied`；测试/脚本临时文件放 `target/`。
- 大仓库/长输出：`cargo test` 输出用 `Select-String 'FAILED|panicked|test result: FAILED|left:|right:'` 过滤；不要把全量输出贴回上下文。
- `.superpowers/`、`target/` 均 gitignore；`.superpowers/.../scripts/` 存有本轮所有补丁/验证脚本（可参考）。
- 未跟踪 `plugins/`（MCDReforged 插件参考）与 `skill/` 是本地素材，**勿提交**。
- 提交信息用中文；提交前 `git status --short` 核对（本仓库包含 `Cargo.lock`）。

## 5. 远端与发布流程（sha256 坑！）

- GitHub 仓库 `CreArtPi/Atlas-Daemon` 是 **sha256 对象格式**；本地 `D:\atlas-MCDR` 是 sha1，**git 无法直接 fetch/push**（`mismatched algorithms` / `does not support this repository's hash algorithm`）。
- 现行做法：维护 `target/push-sha256`（sha256 快照仓库，已跟踪 `origin/main`）。
  - 同步更新：`git archive --format=tar HEAD -o target/snapshot.tar`，在 `target/push-sha256` 解包 → `git add -A && git commit` → `git push origin main`。该快照只保留 `main` 当前快照（保留初始 `LICENSE` 提交）。
  - 本地主仓库的 `origin` 指向同一 URL，但仅作标记，fetch/push 会因算法不匹配失败。
- 认证：无 `gh`；Git Credential Manager（`git credential-manager` v2.9）已存 GitHub 凭据，token 作用域 `gist, repo, workflow`。取凭据：
  ```powershell
  Set-Content target\credin.txt -Value "protocol=https`nhost=github.com`n`n" -NoNewline -Encoding ascii
  cmd /c "git credential fill < target\credin.txt > target\credout.txt 2> target\credout.err"
  # 读取 target\credout.txt 的 password=；用完删除 cred* 文件；不要打印 token
  ```
- 发布（本次已做，后续版本照做）：
  1. `cargo build --release -p atlas-cli`；打 zip（`atlas-cli.exe` + README/USAGE/PLUGIN_DEV + `examples/minimal-node` + LICENSE）；算 SHA-256。
  2. 写 release notes；`POST /repos/CreArtPi/Atlas-Daemon/releases`（tag `vX.Y.Z-alpha.N`、`target_commitish: main`、`prerelease: true`、`draft: false`、`make_latest: "false"`）。
  3. 上传资产：`POST https://uploads.github.com/repos/CreArtPi/Atlas-Daemon/releases/{id}/assets?name=...`（`Content-Type: application/zip`）。
  4. PowerShell 的 `Invoke-RestMethod` 不要直接把 `Get-Content` 结果当 JSON body（会序列化成 FileInfo）；用 Python 写 JSON 文件后 `[IO.File]::ReadAllBytes` 作为 body。`curl.exe` 本机 schannel 吊销检查失败，加 `--ssl-no-revoke` 或不用 curl。
  5. 验证 release/tag/asset digest，删除凭据临时文件。
- 当前 release：id `486192220`，tag `v0.1.0-alpha.1` → `364589c`；资产 4,666,389 字节，SHA-256 `cff0903848d7f71979e150b4a0622c476b61efa733263105bf485bce5ed28de2`。`target/release/RELEASE_NOTES_v0.1.0-alpha.1.md`、`payload.json`、`release_id.txt` 留在本地 target。
- 若要上传新的本地提交：先同步 `target/push-sha256` 快照并 push，再在该远端 commit 上打 tag/release（不要假设本地 sha1 提交存在远端）。

## 6. 已知缺口 / 下一步优先级

> P0 批次（时钟/server_write/permission_set/一次性定时任务/动态补全/事件取消与裁决/配置 JSON/失败持久化）已落地；以下为剩余项按优先级：
0. **Atlas Configuration Hub**：Phase 1（P38）+ Phase 2（P39：Minecraft 发现/内置 Schema/Watcher/Reload-Apply/旧写路径收口/事件与 CLI 扩展）已落地（见 `docs/CONFIG_HUB.md`）；Phase 3–5 待实施：WASM Host API/API 1.1/新权限与 grants/`config.watch` 事件投递/旧 9 配置 API 委托 → 远程 `config.request/response`/Principal/Scope/幂等 → Mod/Plugin Provider/组件适配器/模板/多节点/多文件事务/运行时写。**FR-PLG-15 manifest 配额**：已落地（P17）；**FR-PLG-16 签名信任根/吊销拉取缓存**：已落地（P18，见 USAGE §11.22 / PLUGIN_DEV §10.3）；**FR-CAP-03 磁盘配额与清理**：已落地（P19，见 USAGE §11.23 / PLUGIN_DEV §13）；**FR-EVO-03 迁移预检**：已落地（P20，见 USAGE §11.24 / PLUGIN_DEV §13）；**FR-XS-14 节点调试口**：已落地（P21，见 USAGE §11.25）；**FR-OPS-06 指标导出**：已落地（P22，见 USAGE §11.26）；**FR-SEC-01 审计日志**：已落地（P23，见 USAGE §11.27）；**FR-EVO-02 配置 schema 迁移**：已落地（P24，见 USAGE §11.28）；**FR-EVO-01 升级路径与自检**：已落地（P25，见 USAGE §11.29）；**FR-OPS-08 链路追踪标识**：已落地（P26，见 USAGE §11.30）；**FR-OPS-07 健康与就绪探针**：已落地（P27，见 USAGE §11.31）；**FR-EVO-05 原生插件 API 版本化**：已落地（P28，见 USAGE §11.32）。
1. **异步事件监听器（FR-EVT-06）**：事件层已落地（P36：`EventBus::register_async`/`register_fallback_async`，阻塞型事件等待异步监听器、非阻塞 fire-and-forget、panic 隔离、`DispatchReport` 异步统计）；原生插件回调仍同步、阻塞型事件仍只走 gate；Python `async def` 映射依赖 FR-HOST-02/FR-PLG-12 运行时（未实现）。
2. **玩家能力**：玩家观察（FR-EVT-07）已实现（在线列表/UUID/`player_info`）与权限查询（`permission_level`）；按需求文档不实现玩家处置；大 payload 现经句柄传递（满足 FR-PLG-09/AC-PLG-11，未用共享内存）。
3. **模块侧能力/系统信息**：按架构 §4/§7，系统信息与文件管理由模块经主机通道/SSH 完成；节点宿主提供 `atlas.sysinfo` 仅供插件读取宿主视角（P16）。
4. **大 payload 边界（FR-PLG-09/AC-PLG-11）**：当前经句柄传递即满足文档要求（不得穿过 WASM 线性内存边界）；未使用共享内存。
5. **事件增强**：事件修改/全局取消（P8）、时间/生命周期/自定义事件（P15 CBOR 载荷）已支持。
6. **`preference` 子命令**、`cmd` 插件命令（当前不加载插件）。
7. **失败/持久化增强**：失败记录查询/时间戳/清理、时间窗退避与自动禁用状态标注；配置变更通知/浮点 typed API/枚举键。
8. **模块/链路收尾**：`file.read@1`/`file.write@1`/`file.upload@1` 已落地（P37）；剩余 `node.status@v1` 周期重发、心跳资源字段、`[link]`/`[gate]` 日志入上报、链路自身错误上报、模块握手限流；文件接口的删除/重命名/移动不在操作集合内（需求仅列目录/读取/写入/分片上传）。
9. **测试/平台/安全**：Linux/macOS 实测、第三方插件兼容回归、`docs/atlas/` 同步线上；沙箱同进程非 OS 级隔离（评估进程隔离/默认签名策略/在线吊销与密钥轮换）。

## 7. 文档与代码地图

- 全部功能场景化总览：`docs/FEATURE_GUIDE.md`（使用指南，2026-12-20 新增）。
- Configuration Hub：`docs/CONFIG_HUB.md`（Phase 1+2 已实现行为、Provider/Schema/权限/CLI/错误码、限制与 Phase 3–5 路线图）；Phase 0 设计：`docs/superpowers/specs/2026-12-20-atlas-configuration-hub-phase0-design.md`。
- 用户使用/命令/ABI/迁移：`docs/USAGE.md`（§4 内置命令、§5 插件 ABI、§6 模块链路、§9 已知限制、§11 迁移说明）。
- 插件开发：`docs/PLUGIN_DEV.md`（§8 命令匹配与帮助、附录 A WAT、附录 D 迁移）。
- 总览/状态：`README.md`「命名约定 / 当前状态 / 尚未实现」。
- 示例：`examples/minimal-node/README.md`、`examples/minimal-node/walkthrough.py`（WAT 旧 ABI → `!!ping`/`!!adm`）。
- 关键源码：
  - `crates/atlas-core/src/builtin.rs`：命令树、`!!help`、插件匹配、补全（`execute_with_plugins` / `suggest_with_plugins`）。
  - `crates/atlas-core/src/controller.rs`：`handle_input`、玩家聊天、`run_builtin_command`、控制循环。
  - `crates/atlas-core/src/plugin.rs`：`PluginControl` trait、`PluginCommandInfo`。
  - `crates/atlas-plugin/src/wasm.rs`：ABI 导入/导出、配额、句柄、trap 重建（ABI 权威）。
  - `crates/atlas-plugin/src/host.rs`：注册校验（`validate_command_identity`）、命令表、帮助/`plugin info`、失败策略。
  - `crates/atlas-plugin/src/command_args.rs`：参数规格解析/校验/候选。
  - `crates/atlas-plugin-sdk/src/lib.rs`：SDK。
  - `crates/atlas-link/src/*`：协议；`crates/atlas-cli/src/main.rs`：CLI（`cmd_builtin`、`run` 主循环、动作映射）。
  - 夹具：`crates/atlas-plugin/tests/fixtures/prefix_commands.wat`（`!!pb`/`!!here`/`@foo`/`@@bar` + 保留命名空间尝试；被 `atlas-plugin` 与 `atlas-cli` 测试共用）。
- 测试入口：`crates/atlas-core/tests/builtin.rs`（命令/插件路由）、`crates/atlas-plugin/tests/wasm.rs`（ABI/宿主/端到端 `prefixed_plugin_commands_end_to_end_help_info_and_suggestions`）、`crates/atlas-cli/tests/cli.rs`（`run_custom_prefix_plugin_commands_and_help_in_run`、`cmd_rejects_retired_root_and_plugin_commands_without_run_loop` 等）。

## 8. 常见坑速查

- `!!MCDR` **不是**兼容别名：所有文档/示例/测试的旧写法都已改；若新增残留检查，只允许迁移说明/历史文档/负向测试出现 `!!MCDR`（`docs/atlas/`、`spike/rust-plugin/REPORT.md`、保留命名空间实现与测试）。
- P39 Configuration Hub Phase 2 易错点：
  - **发现是只读的**：`discovery.rs` 不写文件、不授予写权限、不跟随符号链接；根/extra 根 canonical 必须位于 workdir（绝对/越界 → warning 跳过/回退；Phase 2 不支持 outside workdir 根）；`max_files` 计总配置数（已知文件始终登记）；ID 冲突时**所有**冲突项加 `--hash6`（seed=relative_path，确定性）。
  - **自动注册**：`ConfigService::open`/`watch_tick` 自动发现并注册；`config discover` 默认展示（候选已注册），`--register` 仅对尚未注册候选补登记（幂等）；`workdir/config/**` 会被登记为 `minecraft.config.*`，与插件私有配置目录重叠 → Phase 3 处理；泛发现默认只读/未校验（`unvalidated_write=false`）。
  - **Properties 扁平键**：`rcon.password`/`query.port` 在 Schema 中是扁平键；服务层对 Properties 用 `ConfigPath::literal`；schema 查 secret/diff 脱敏需 `parse` 失败时回退 literal（`schema_node_for`）；不要用 `ConfigPath::parse("rcon.password")` 直接查 secret（会拆两段）。
  - **secret 脱敏**：history/diff/事件/审计一律 `[REDACTED]`（含旧路径 apply_text）；history 的 actor/principal 来自 `context_identity` 的 `.1/.2`（source, actor, principal），旧路径 `ConfigContext::legacy(source, actor, principal)` 顺序不要写反。
  - **watcher**：无独立线程（`run` 主循环按 `watch.interval_seconds` 轮询）；外部变更与上一快照 diff → 纯注释变更 `changed_paths=[]` 且**不置 pending**；非法外部 → `ParseError` + `valid=false`、不覆盖、不可写；外部恢复为最后有效原文 → 清 ParseError 不推进 revision；外部删除 → `NotFound`/`valid=false`、不推进 revision，重建后 +1；新文件自动注册。
  - **reload/apply**：离线 CLI **不执行**组件热重载/插件重载/重启；`config apply --restart` 仅 `restart_requested` + 保留/置 `PendingRestart`（不推进 applied）；`config reload` 对待重启 → `CONFIG_RESTART_REQUIRED`、待热重载 → `CONFIG_RELOAD_UNSUPPORTED`、file-only → `applied=false/apply_state=file_only`；`mark_applied(Restart|Reload|Startup)` 由真实执行者调用；启动装载用 `Startup`（服务端尚未启动）；`!!atlas reload config` 无 pending 用 `Startup`、有 pending_restart 保留；`config_hub.*` 为 `none` 策略（运行中改 watch 配置需重启 `run`）。
  - **旧写路径**：`atlas-cli run/cmd` 用 `NodeRuntime::load_with_config_backend`；核心单测/嵌入方 `NodeRuntime::load` 仍走旧路径（保持回归对照）。`config.yml` 默认键补齐经 Hub `patch`（保留注释/未知键）；`permission.yml` 旧路径仍由 `PermissionFile` 渲染（非语义注释丢弃，与旧一致；`extra`/`PermissionMeta` 保留）；`atlas.permission` 的 `default_level` 接受名称与数字别名（`0..4`，字符串/整数；写回规范化为名称）；普通 `config.write` 不能写 permission.yml。
  - **审计**：`run`/`cmd` 的 Hub 审计进 `QueueAuditSink`，启动/主循环/命令末尾统一刷入同一 `AuditLog`（不要另开第二个 AuditLog 并发写）；`config` CLI 用 `CliAuditSink` 单写者。
  - **事件**：`atlas.config.*` 已加入 `ATLAS_EVENTS`（12）；`run` watcher 事件派发 EventBus；插件 `dispatch_event` 对 `atlas.config.*` 要求 manifest `config.watch`（Phase 2 manifest 不接受 → 插件不会收到）；不要把配置事件绕过门控直接发给插件。
  - 过渡限制：`reload.auto_restart/auto_reload` 预留未执行；`atlas.runtime` 仅在运行中的 `run` 进程内实时（独立 CLI 为静态基线）；无 `logs/latest.log` 版本探测；符号链接测试在 Windows 跳过（Linux/CI 需跑一次 `--test discovery`）。
- P38 Configuration Hub 易错点：
  - `ConfigService` 为同步 API；写互斥用**锁文件**（`create_new`，跨进程 + 同进程多线程），不要改成进程内 Mutex 泄漏或忽略文件锁；锁文件 30s 陈旧清理、等待超时 `max_lock_wait_ms`（`CONFIG_CONCURRENT_MODIFICATION`）。
  - 写路径顺序：权限（含 secret/保护 ID）→ 可写/只读/未校验检查 → 锁 → 磁盘 hash 与 `expected_revision` 冲突检查 → Provider 最小编辑 → 重解析 + Schema 校验 → Diff → dry-run → 快照 → 提交前 hash 复核 → 原子写 → revision/state/history → 审计 → 事件；**写文件 ≠ 生效**（Phase 1 `applied=false`、`applied_revision` 不推进；pending 由 Schema `reload_strategy` 决定）。
  - 外部修改：写前 hash 不符 → `CONFIG_EXTERNAL_MODIFICATION`（不覆盖）；`refresh` 或重开服务采纳（revision+1、快照/历史、`external_changed`）；**重开 CLI 时 revision 依赖 `.atlas/config-hub/state.json`**，不要只靠快照目录推断（否则 revision 重置为 1）。
  - 注释/未知键保留：YAML/JSON/Properties 为最小编辑；`apply_document` 强制 Canonical（会丢注释并 `canonical_rewrite` 警告）；`PreserveOnly` 下无法保留结构 → `CONFIG_UNSUPPORTED_EDIT`；未知字段保留并 warning（`additional_properties=false` 才报错）。
  - 未校验配置：`schema=None` → status `Unvalidated`、默认只读（`CONFIG_UNVERIFIED_WRITE`）；`config_hub.unvalidated_write=true` 只允许基础 set/delete/patch，`apply_document` 仍拒绝。
  - 权限：旧 `config.read/write` 仅 `plugin.<自身 id>.config`；`config.minecraft.write` 不能写 `atlas.permission`/`atlas.node`；保护 ID 不可被 grants 覆盖；写**整个**含 secret 字段的文档/回滚需 `config.secret.write`；远程策略默认关闭且为硬边界。Phase 1 插件 manifest 仍只接受旧 18 项权限（新权限常量未接入 manifest，Phase 3）。
  - 脱敏：history/diff/事件/审计一律 `[REDACTED]`（快照/手动备份是原始文件副本，位于 `.atlas/config-hub/`，不经 API 返回内容）；测试断言 secret 明文不出现在 history/audit。
  - 过渡限制：Phase 1 期间 `NodeRuntime::load` 仍用旧 `fs::write` 补默认值；不要在同一 workdir 上让 `run` 与 `config` CLI 同时写 `config.yml`（Phase 2 收口）。
  - `config` CLI：JSON 模式外部变更提示写 stderr（不能污染 stdout JSON）；`--output json` 输出 `{"ok":true,"result":...}`/`{"ok":false,"error":...}`；`validate` 非法退出 1。
- P37 文件接口易错点：
  - 能力上报：只有 `file_interface.enabled && !allowed_roots.is_empty()`（且根目录存在为目录 canonicalize 成功）才在 Hello 上报 `file.read@1`/`file.write@1`/`file.upload@1`；默认 `allowed_roots: []` → 能力省略、请求回 `NP.file.disabled`；能力在握手时确定，改配置需重启。
  - 白名单：相对路径基于 `<workdir>`；先词法规范化（`.`/`..`，越根拒绝），再 canonicalize 最长已存在前缀（解析符号链接）并拼接后缀，最后必须落在规范化根内；符号链接逃逸与 `..` 逃逸都要拒绝（单测覆盖）；白名单空=全部拒绝；不存在的根被忽略并告警。
  - 敏感分级：`secret`（`.atlas/keys/`、`node.key`、`.env*`、`id_rsa*`/`id_ed25519*`、密钥扩展名、名称含 secret/credential/password/token）读/写/上传全部拒绝 `NP.file.sensitive_denied`（审计 denied）；`sensitive`（配置/文本扩展名）允许但标记；`list` 会列出 secret 名称/分级（不返回内容）。
  - 协议与帧：`file.read@v1` 回 `query.answer@v1`（`kind=file_list|file_read`，`data` 是 CBOR map，读内容为 `data` Bytes）；`file.write@v1`/`file.upload@v1` 回 `node.result@v1`（`component=file`）；读/写/分片上限夹取至 512 KiB（1 MB 单帧限制）；写/上传覆盖目标为原子 `rename`；上传 `upload_id` 由模块提供（1–64 `[A-Za-z0-9_-]`），分片必须顺序 offset；上传会话上限 `max_concurrent`，超时主循环清理。
  - 审计：文件动作**不记 accepted**，只在执行后记一条最终审计（`remote.file.read|write|upload`，`target=op:path`/`op:upload_id:path`，`result=ok|error|denied`）；越权/敏感/上传会话上限/限流拒绝均为 denied；`audit::describe_inbound` 的 target 用于限流拒绝与日志（与最终审计 target 一致，截断 160 字符）。
  - FR-XS-25：文件请求必须走主循环现有 `remote_limiter.admit("module", now, pending)`（不得另立限流器）；超限读请求回 `query.answer` 失败、写/上传回 `node.result` 失败；`NP.limit.*` + 审计 denied；上传会话并发另由 `file_interface.max_concurrent` 限制（`NP.file.upload_limit`）。
  - 不提供删除/重命名/移动；崩溃可能残留隐藏临时文件（列目录会跳过）；模块侧权限组交集/用户身份仍在模块侧（节点只强制白名单/敏感/限额/审计）。
- P36 异步监听器易错点：
  - 阻塞型判定：`dispatch` 用 `event.is_blocking()` 决定等待；`dispatch_blocking` 强制等待（用于非阻塞名但需等待的场景/映射层显式语义）；非阻塞事件不等待异步监听器，异步修改/取消不保证影响后续监听器。
  - 顺序：阻塞型事件按 `(priority,id)` 升序，遇到异步监听器 join 后再继续；异步监听器里的 `set_payload`/`cancel` 对后续监听器可见；非阻塞事件异步监听器在后台线程跑，同步监听器继续执行。
  - 错误：同步 panic + 被等待的异步 panic 计入 `failed` 并写入 `errors`/`async_errors`；非阻塞异步 panic 无法计入返回的 `failed`，通过 `pending_errors()`（现返回 Vec）/`take_errors()` 读取；`DispatchReport` 新字段需在所有字面量中补齐（测试用 `..DispatchReport::default()`）。
  - 原生插件转发监听器仍同步注册（P8 修改/取消语义不变）；阻塞型事件仍只走 gate（插件收不到）；不要把阻塞事件改为总线派发给插件。
  - FR-XS-25 文件接口部分（已随 P37 落地）：文件请求复用 `remote_limits`（`RemoteLimiter::admit`），超限写审计 `denied`、读回 `query.answer` 失败；保留同一原则：文件接口不得另立限流器/字段集；上传会话并发另由 `file_interface.max_concurrent` 限制。
- P35 服务端目录易错点：
  - 旧配置兼容：`working_directory` 缺失时 `fill_config_defaults` 必须排除默认 `server`（`NodeRuntime::load` 与 `builtin::reload_config` 共用），否则旧工作目录被静默迁移；显式 `""` 保持空；仅新 `init` 模板写 `server`。
  - `init` 冲突预检在写任何文件之前（`fs::symlink_metadata(server).is_ok() && !server.is_dir()` → `NodeError::Layout`），避免部分初始化；`server/` 已存在目录保持原样（不改权限/不删文件），仅新建时 Unix 设 0755。
  - `server_process_config()` 已是统一解析点（run/`NodeRuntime::start`/cmd 共用）；相对路径按 `<workdir>` 解析、绝对路径原样；空/缺失用 `ProcessConfig` 默认（继承 cwd）。
  - Windows 测试里 YAML 绝对路径不要用双引号（反斜杠转义）；用未加引号的标量或单引号。
  - `server/` 不加入 `plugin_directories`、`data/` 配额/孤儿清理、upgrade 备份/清理清单；`self_monitor.disk_used_bytes` 仅统计 `logs/+data/+.atlas/`（不含 `server/`）。
  - walkthrough 示例：`fake-server.*` 放 `server/`，配置 `working_directory: server`，启动命令用相对脚本名（验证 cwd）。
- P34 自治模式易错点：
  - `autonomy.heartbeat_*` 同时驱动链路 `HeartbeatConfig`（`LinkOptions.heartbeat`）与自治监视器；配置夹取保证 `interval ≤ degraded ≤ offline`；测试用短阈值（1/2/2 秒）触发。
  - 不可达计时从首次观察到非 `online`（degraded/offline）开始累计；`offline_downgrade_seconds=0` 不进入自治；`enabled=false` 无事件；无 `--link` 不产生事件；链路 metrics `state` 空串按 `offline` 处理。
  - 自治进入/退出日志前缀：心跳感知 `[autonomy]`，模式切换 `[MCDR]`；写控制台 + `logs/MCDR.log`；指标 `atlas_autonomy_mode`/`atlas_autonomy_offline_seconds` 在 metrics 块更新（`autonomy_monitor` 需在 metrics 块前 observe）。
  - 权限待应用：`PendingPermissions` 只保留最新（覆盖计数 `superseded`）；`apply_permission_push` 改 `pub(crate)` 供 autonomy 模块调用；补写成功后回报 `PermReport::Written`（`related_event_id`=原下行事件 ID）；权限文件头部版本为 `# atlas-version: v2`（不是 YAML `version:`）；加载生效仍靠 reload/重启。
  - 远程指令积压/丢弃与跨服缓冲不另立实现：分别由 `remote_limits`、outbox（P0/P1/P2）/日志队列承担；模块侧离线排队不在本仓库。
- P33 远程限流易错点：
  - 判定顺序：先并发（`current + queued > max_concurrent`；`queued = LinkHandle::pending_actions()`，取出动作时递减）再速率（令牌桶；每来源独立桶，按毫秒差补令牌、cap=burst）；拒绝时不消耗令牌、不执行动作。
  - 超限必须同时：审计 `result="denied"`（不记 accepted）、控制台/节点日志、`node.result@v1` 失败（`related_event_id`=下行事件 ID，`error_code=NP.limit.*`，`component=limit`）；`query/player/perm/bridge` 被拒时统一回 `node.result@v1`（不再发 `query.answer@v1`/`perm.*`）。
  - 默认值需兼容既有链路 e2e 的突发批量（默认 `burst=40`、`max_concurrent=32`）；测试可用低阈值（burst=2 / max_concurrent=2 + 4 条 query）稳定触发；`pending_actions` 计数需在 link 线程先加后发送、发送失败回滚。
  - 来源维度当前统一 `module`（与审计占位一致）；文件接口属 M1 未实现，插件 `atlas.file_*` 走沙箱权限/配额，不在此限流器内。
- P32 节点自监控易错点：
  - 字段唯一集：`memory_rss_bytes`、`handle_count`、`disk_used_bytes`、`log_report_queue_depth`、`link_outbox_depth`（FR-MGR-02 资源占用字段）；阈值判断、日志、`node.resources@v1` 共用同一套名字，勿另立字段；`self_monitor.memory_mb/handles/disk_mb/queue_depth` 为阈值配置（0=关闭该项）。
  - 严格大于才算超阈值；等于不告警；平台不可采集（`None`）跳过该项；`disk_used_bytes` 仅统计 `logs/`+`data/`+`.atlas/`（不含 `plugins/`、`config/`）。
  - 上报为 P2（可丢弃，`idempotency_key=node.resources:<event_id>`），走 `LinkHandle::report_resources` → 链路线程 `ResourceReport` 通道；未建会话入 outbox；不新增能力标识（属 §7.1「硬件与资源指标快照」数据项）；不写审计。
  - 首次采样在启动后一个间隔；e2e 用 `interval_seconds: 1` + 低阈值（`memory_mb: 1`/`handles: 1`）触发；`workdir` 参数为 `&Path`，队列深度需转 `u64`。
  - 测试/允许列表：既有链路 e2e 的“外发事件只允许已定义子类”列表已加入 `node.resources@v1`。
- P31 开发者模式边界易错点：
  - `developer_mode` **只做门禁**（usage 显示、`plugin`/`migrate` 开发子命令、`run` 调试口）；**严禁**在权限判定（`CommandContext`/`PermissionLevel`）、签名校验、调试口鉴权/回环、审计、插件沙箱/配额等安全路径读取它。
  - 开发者模式下：`!!atlas` 仍需 admin；`--as-player` 玩家权限不变（默认 user，不能自提权）；控制台 owner 是原有行为；`permission.yml` 不被改动。
  - 开发者模式下：`signature_policy: enforce` 照常拒绝未签名/不受信任插件；调试口仍要求 token 且仅回环（无/错 token 401；缺 token 或非回环启动失败）。
  - 回归测试：`developer_mode_grants_no_privileges_and_keeps_signature_policy`、`developer_mode_gates_debug_http_interface`（含 401、缺 token、非回环）。
- P30 开发者模式易错点：
  - 默认关闭；`--developer-mode` 是全局参数，`main` 先移除再分发（避免破坏子命令位置参数），可放任意位置；`ATLAS_DEVELOPER_MODE=1|true|yes|on` 为环境变量；`config.yml developer_mode: true` 对 `run`/`cmd`/`migrate scan --dir`/`plugin ...`（读取 `--dir` 或 cwd 配置）生效。
  - 关闭时：`plugin pack|sign|validate`、`migrate scan|precheck` 退出 2；`run` 若 `debug_http_enabled: true` 直接退出 1；`usage` 不列出这些入口；`upgrade check` 内部扫描与 `migrate config`/`audit`/`storage`/`upgrade`/`metrics`/`health`/`cmd` 不受影响。
  - 新增开发专用命令/配置时同步 `developer.rs`、`usage(developer)`、测试与文档；不要误把 `migrate config`、`upgrade`、`audit` 等运维功能纳入隐藏范围。
  - 测试/示例调用开发工具需加 `--developer-mode`（如 `atlas-cli --developer-mode plugin pack ...`）；`walkthrough.py` 已同步。
- P29 迁移扫描易错点：
  - `migrate scan` 的 `KNOWN_HOST_IMPORTS` 必须与 `wasm.rs` 的 `atlas.*` 导入集合保持一致（当前 55 项，含 `now_ms`）；新增 ABI 时同步该表，否则会被误报为未映射（high），并连带 `upgrade check` 判为阻塞。
  - `now_ms` 是 P0 起的无权限时钟导入；回归测试 `scan_recognizes_now_ms_as_known_host_import` 直接断言无「未映射 API」发现。
  - `signature` 回环 HTTP 测试的刷新步骤可能瞬时失败回退旧缓存（`StaleFallback`）：`fetch_for_test` 会重试至真正 `Fetched`，且命中次数断言改为「缓存读取不增加命中、刷新才增加」，避免并发/重试导致的偶发失败。
- P28 API 版本化易错点：
  - `PLUGIN_API_VERSION` 当前 `1.0`；manifest `api_version` 需带引号（`"1.0"`，否则 YAML 解析为浮点导致校验失败）；缺失按 1.0 兼容。
  - 兼容校验在 `PluginHost::try_load`（所有 load/reload/enable 路径）；`migrate scan` 用同一 `check_plugin_api_version` 报 high；`upgrade check` 随之将 high 插件列为 block。
  - 弃用告警在 `WasmRuntime::load` 扫描模块 `atlas` 导入后写入 `logs`（warn 级）；旧 ABI 仍可加载/执行；测试断言日志时需过滤含「已弃用」的行。
  - `DEPRECATED_HOST_IMPORTS`（register_command/set_command_args）在 manifest.rs；新增弃用项需同步文档与迁移提示。
- P27 健康探针易错点：
  - 默认关闭；`health_bind` 必须回环；独立端口（默认 18767，避免与调试口 18765/指标 18766 冲突）；无鉴权（回环本地探针）。
  - `/healthz` 存活（进程存活 200）；`/readyz` 就绪：主循环启动后 200，退出流程开始后 503；不要求服务端运行（看响应里的 `server_running`）。
  - 只读无写操作；POST 405、未知 404；`Cache-Control: no-store`；启动日志不打印 token（无 token）。
- P26 追踪标识易错点：
  - `trace_id` 仅在 `event.bridge@v1` 载荷；`link::normalize_trace_id` 只允许 `[A-Za-z0-9_.:-]`、1–64 字节；非法忽略并告警；缺省用下行 `event_id`。
  - 审计 `trace_id` 仅非空写入规范字段 → 历史审计日志（无 trace_id）仍可 verify；CSV 表头新增 `trace_id`（位置在 event_id 与 prev_hash 之间）；`audit tail` 显示 trace_id。
  - 远程动作 trace：跨服消息取载荷 trace（缺省 event_id），其余远程动作取 event_id；控制台命令 trace 为空；`atlas.bridge_message` 插件载荷仍为消息文本，不含 trace。
  - 节点日志 `[bridge] ... (trace_id=...)` 写入 `logs/MCDR.log`；控制台不打印该行（原有行为）。
- P25 升级工具易错点：
  - `upgrade` 不自动升级/替换进程、不自动重启；仅自检/计划/备份/回滚。
  - `check` 的 block：配置未来版本/解析失败、缺 config.yml/permission.yml、插件 high 风险、目标协议主版本不符；warn：待迁移配置、插件仅 medium、目标协议次版本差异；`--strict` 将 warn 视作失败。
  - `backup` 目标目录必须不存在或为空；清单 `backup.json` 含 files；`rollback` 先校验备份文件齐全再逐文件临时文件+rename 恢复；`--with-plugins` 需备份含 plugins，当前 plugins 重命名为 `plugins.before-rollback.<ts>`（不删除）。
  - 插件兼容性直接复用 `migrate::scan_plugins`；协议版本来自 `SUPPORTED_VERSIONS`/`FRAME_VERSION`；`upgrade check` 不启动服务端。
- P24 配置迁移易错点：
  - 迁移在 `NodeRuntime::load` 内、`init_layout` 之后、读取配置之前执行；`config.yml` 与 `.atlas/node.yml` 都会处理；`init` 默认模板含 `schema_version: 1`，示例配置也已加。
  - 备份命名 `<file>.bak.<unix_ts>`（冲突追加 `-N`）；只有实际迁移才备份；已是当前版本/未来版本都不备份；失败时清理备份与 `.tmp`，原文件不变。
  - `schema_version` 高于当前（如 99）拒绝加载；`migrate config --dry-run` 不写文件；默认应用；`migrate scan` 仍为插件预检。
  - `fill_defaults` 在迁移后执行；旧配置迁移后仍保留 MCDR 兼容键；`permission.yml` 不参与本迁移。
- P23 审计易错点：
  - 哈希链：`hash = SHA-256(prev_hash + "\n" + canonical_fields_json)`（字段顺序 seq/ts/source/actor/principal/action/target/result/event_id/prev_hash）；校验必须用同一 canonical 序列化；`audit.log` 行尾追加 `"hash"` 字段。
  - 轮转：`audit_max_file_bytes` 写前超限时把活动文件改名为 `audit-<首ts>-<末ts>.log`，链尾保持；`audit_retention_days` 只在启动时清理过期片段并写 `audit.anchor`（最后清理片段的 seq/hash）；活动文件不直接清理。
  - 写入失败只计数+告警（首次/每 100 次），不阻塞主流程；`cmd` 也会写审计；远程动作载荷无模块用户 ID → `actor=module`/`principal=atlas:module`（占位，待 FR-PERM-03 身份接入）；远程动作记 `result=accepted`，失败详情看 `node.result@v1`。
  - 控制台结果按输出文本启发式（含 失败/错误/未知/权限不足/无法/拒绝/未找到 → error）；`audit verify` 失败退出 1；`export --since/--until` 闭区间。
- P22 指标导出易错点：
  - 默认关闭；`metrics_bind` 默认 `127.0.0.1:18766`；绑定非回环地址必须配 `metrics_token`/`metrics_token_file`；`metrics_token` 可选（回环可不配），配置后 `/metrics` 需 Bearer/X-Atlas-Token。
  - 指标由主循环每轮更新（事件延迟 `EventBus::dispatch_latency_summary` 排序最近 ≤2048 样本；插件耗时来自 `WasmRuntime` 的 `event_time_us`/`command_time_us`；日志吞吐为 5s 窗口；链路指标来自链路线程 `LinkMetrics`）。
  - 指标导出与日志上报独立（不走 `log.entry@v1`）；`/metrics` 之外路径 404、非 GET 405；无 CORS/HTML/写操作。
  - 插件耗时用 `std::time::Instant` 统计，极快回调可能为 0（测试用循环放大耗时）；事件计数含生命周期事件。
- P21 调试口易错点：
  - 默认关闭；启用必须同时有非空 token（`debug_http_token` 或 `debug_http_token_file`）；`debug_http_bind` 非回环直接启动失败；`cmd` 不启动调试口。
  - 鉴权用 `Authorization: Bearer <token>` 或 `X-Atlas-Token`；401/404/405/431 均为 JSON；无 CORS/HTML/写接口；启动日志不打印 token。
  - 快照由主循环每轮刷新（`/status` 的 running/pid/在线人数/插件数；`/plugins` 的 loaded 列表；`/failures` 最近 20 条）；调试口线程独立，读超时 2s、请求头 ≤16 KiB。
  - 测试用临时回环端口（先 bind 再释放）；CLI e2e 通过 `debug_http_request` 直连校验状态码与 JSON 字段。
- P20 迁移预检易错点：
  - `migrate scan` 纯静态：不加载 WASM、不执行插件、不启动服务端；`--strict` 仅在存在 high 时退出 1，默认退出 0；`--output` 写报告并同时打印。
  - 已知 host 导入表（54 项）与 `wasm.rs` linker 手工同步：新增 host API 时需同步 `migrate.rs` 的 `KNOWN_HOST_IMPORTS`（否则会误报未映射）；旧 ABI 记 medium（`register_command`/`set_command_args`）。
  - 开发目录未签名在 `warn` 策略下记 medium（非 high）；`enforce` 下记 high；`.disabled` 记 medium。
  - Python 插件只做文本识别（导入/API 名/requirements/PLUGIN_METADATA），因兼容运行时未实现均按未映射处理（high）；`.mcdr`/`.pyz` 无法展开，直接 high。
- P19 磁盘配额易错点：
  - `plugin_data_quota_mb` 是**单插件** `data/<id>/` 总配额（默认 16；0=禁用）；`file_write` 与 `store_set_json` 写前检查（含 `store.json` 与 `files/`），超限返回 `-5` 且不落盘；`file_delete`/`store_delete` 释放；不自动删插件数据。
  - `.atlas/cache/`（含 `repo/` 预留）按 `cache_quota_mb`（默认 32）与 `cache_max_age_seconds`（默认 7 天）清理：先年龄、后 mtime 最旧优先；`cache_cleanup_on_start` 默认 true；`storage prune` 显式清理；`--data-orphans` 才删孤数据目录（按 `plugins/*/manifest.yml` 的 id 判断）。
  - 测试临时目录用 `target/test-tmp`（不要用系统 temp，Windows 下可能 PermissionDenied）；`storage` 是 CLI 子命令，不在内置命令 `!!atlas` 中。
- P18 签名来源易错点：
  - `config.yml` 键：`signature_policy`/`trust_file`/`revocation_file`/`trust_cache_ttl_seconds`；CLI 参数优先；相对路径相对节点工作目录；`--trust` 可为文件或 URL。
  - URL 拉取依赖系统 `curl`（`--fail -L --max-time 5 --max-filesize 262144`）；缓存文件名 `<prefix>-<fnv64>.txt` + `.meta`；TTL=0 表示总是重拉；停服时 TTL 内仍命中缓存、超 TTL 回退旧缓存并告警；无缓存失败。
  - 信任与吊销合并；吊销优先于信任；`plugin validate --cache-dir` 才写缓存，默认不缓存。
- P17 配额易错点：
  - manifest `limits` 只能低于/等于宿主上限；超过、为 0、未知字段 → 加载失败；未声明字段沿用宿主默认；`max_instances` 宿主上限固定 1。
  - 生效配额按插件保存在 `WasmRuntime::effective_configs`；实例化、`StoreLimits`、fuel/epoch、句柄检查均读生效值；`reload`/`unload` 时同步维护；`ensure_instance` 重建使用同一生效配额。
  - 句柄配额不足在回调执行前拒绝（事件需 ≥2、命令需 ≥3）；fuel 超限为 trap，事件失败按连续失败策略累计/自动禁用；manifest 校验测试同时覆盖 `to_yaml` 往返。
- P16 sysinfo 易错点：
  - `sysinfo = 0.31.4`（`default-features = false, features = ["system"]`）从本地 cargo 缓存离线解析；新增依赖后需提交 `Cargo.toml`/`Cargo.lock`，构建时 `--offline` 可用。
  - `atlas.sysinfo` 需 `system.read`；每次调用 `System::new_all()` + 100ms 采样（同步阻塞；`on_load` 中调用会阻塞加载）；CPU/内存/进程数为宿主机器整体值，非游戏服务端单独统计；Windows 上 `load_average` 通常为 0。
  - JSON 字段：`host`（hostname/os/os_version/kernel/distribution）、`cpu`（cores/global_usage_percent/brand）、`memory`（total/used/available/swap 字节）、`uptime_seconds`、`load_average`（one/five/fifteen）、`processes`、`node`（pid/os/arch/version）；输出 ≤64 KiB；`out_ptr=0` 只查长度。
- P15 CBOR 易错点：
  - CBOR 模块现在位于 `atlas-core::cbor`；`atlas-link` 新增 `atlas-core` 依赖并 `pub use atlas_core::cbor;`（旧路径 `atlas_link::cbor` 兼容）。
  - `emit_event_cbor` 仍走自定义事件注册/校验（须先 `register_event`；文本与 CBOR 自定义事件共用 ≤32/回调、≤64/轮）；`cmd` 不派发；`EventPayload::Cbor` 的 payload 文本为 `cbor:<hex>`；`event_field` 字段 `kind=cbor`/`cbor.hex`/`cbor.byte_length`。
  - `cbor_to_json` 拒绝字节串与非文本映射键（`-2`）；`cbor_from_json`/`cbor_to_json` 无权限、≤8192 字节、`-6` 缓冲不足；SDK `EventPayload::Cbor` 由 `cbor.hex` 还原。
  - 其他 `EventPayload` 穷尽匹配需补 `Cbor` 分支（CLI 打印、wasm 字段/文本、SDK 等）。
- P14 模板易错点：
  - 模板工程在 `examples/plugin-template/`（独立 `[workspace]`；`cargo build --release --target wasm32-unknown-unknown`）；SDK 之前缺 `PermissionLevel::as_u8` 导致 wasm32 编译失败，已修复；不要提交模板的 `Cargo.lock`/`target`。
  - 玩家处置按需求文档（FR-EVT-07/架构 §7.1）不实现；不要新增 `player_action`/`player.manage`。
  - 模板工程在 `examples/plugin-template/`（独立 `[workspace]`；`cargo build --release --target wasm32-unknown-unknown`）；SDK 之前缺 `PermissionLevel::as_u8` 导致 wasm32 编译失败，已修复；不要提交模板的 `Cargo.lock`/`target`。
- P11–P13 易错点：
  - 异步 HTTP：`http_request_async` 入队即返 `0`（≤4/回调）；结果仅在控制循环 `service_background` 轮询时投递 `atlas.http_response`（直接投递、不经总线、受订阅过滤）；`cmd` 不处理；无取消；HTTPS 经系统 `curl`（需 PATH 有 curl；无内建 TLS；`http_allowed_hosts` 仍生效）。
  - 沙箱外文件：路径必须**绝对**且在 `file_allowed_roots`（`config.yml` 逗号分隔，`run`/`cmd` 注入）内；禁 `..`；canonicalize 校验防符号链接逃逸；写要求父目录已存在；≤1 MiB；列表 ≤256；`-5` 不在允许目录、`-6` 输出缓冲不足；测试用 `fs::canonicalize` 规范化根路径（`CARGO_MANIFEST_DIR` 含 `..` 会被拒绝）。
  - 库插件：现在允许只导出 `atlas_on_rpc`（无事件/命令）；库插件需 `atlas_on_load` 中 `rpc_export`；`reload_changed` 后 `loaded_ids` 顺序可能变为 `["client","lib"]`（按变更文件重载）；依赖声明 `dependencies: [lib@^1.0.0]` 保证首次拓扑加载顺序。
- P10 RPC 易错点：
  - 方法导出仅在 `on_load`/重载后有效（`rpc_methods` 在加载前清除）；调用方需先于/任意时刻调用（目标加载顺序只需在 RPC 处理前已加载）；插件间按调用发生时的加载状态判定；目标未加载/未导出 → `ok:false` 错误回复。
  - `atlas.rpc_reply` 是**直接投递**（不经事件总线，不打印 `[event]`），受订阅过滤；调用方最好不订阅或订阅 `atlas.rpc_reply`/`atlas.*`/`*`；回复 JSON 为 `EventPayload::Text`（`event_field(text.value)` 得完整 JSON；事件载荷文本前缀 `text:`）。
  - 控制循环 `service_rpc` 单轮最多 32 条、每回调最多 16 条 `call_plugin`；嵌套调用在后续循环/下一轮处理；`cmd` 不处理 RPC 队列；无独立超时（目标回调受 fuel/epoch 约束）。
- P9 HTTP 易错点：
  - 仅支持明文 `http://`；主机必须命中 `http_allowed_hosts`（默认空=全部拒绝；`host`/`host:port`/`*`）；CLI `run`/`cmd` 从 `config.yml` 读取；嵌入宿主用 `with_http_allowed_hosts`。
  - 同步阻塞：连接/读/写超时 5s；在 `on_load` 中调用会阻塞加载；无异步/取消/流式/重定向/代理/HTTPS/IPv6 字面量。
  - 响应 JSON `{"status","headers","body"}`（headers 小写键；chunked 自动解码；body UTF-8 宽松解码）；输出缓冲建议 ≥512 KiB（不足 `-6`）；`out_ptr=0` 只查长度（仍会重新发请求）。
  - 错误码：`-2` 参数/URL/非 http、`-3` 权限（记 `permission` 违规）、`-4` 网络/解析、`-5` 主机不在允许列表（不记失败）、`-6` 缓冲不足。
- P8 事件修改/取消易错点：
  - 插件转发优先级已改为 **500**（先于默认 1000 的 CLI 打印/日志采集）；`PLUGIN_LISTENER_PRIORITY` 常量与 `shared` 测试已同步；插件间仍按加载顺序（`a_*` 先于 `obs` 等）。
  - `Event` 保留原始 `payload`，插件修改写入覆盖载荷；监听器/事件字段读 `effective_payload()`；`Event` 仍 `Clone`，`PartialEq` 只比较 name+原始 payload；`DispatchReport` 新增 `cancelled`（测试字面量需带该字段）。
  - `event_set_info_message` 仅对 `Info` 载荷生效（非 Info 返回 `-1`）；`event_set_payload` 置 `Text`/`None`；两者仅事件回调内有效、≤8192 字节、需 `event.listen`。
  - 全局取消只影响插件转发之后监听器（更早优先级/已执行监听器、模块上报不回滚）；事件取消回显仍为“取消后续插件分发”。
- P7 失败策略易错点：
  - `window_ms`/`backoff_ms` 默认 0（关闭），旧行为不变；结构体字面量需带 `..FailurePolicy::default()`；CLI 未暴露配置入口（嵌入宿主可设）。
  - 时间窗与退避均用宿主 `now_ms`（`poll_timers` 更新；CLI 主循环每轮推进）；测试用 `poll_timers(now)` 推进时钟，不要用 `sleep`。
  - 退避期内 `load`/`reload`/`reloadall` 等被 `try_load` 拒绝并记失败；到期后下一次加载自动清除退避标记；`plugin info` 在退避期内显示 `退避剩余：N ms`。
- P6 权限变更事件易错点：
  - 事件由 `PluginHost::set_permissions` 对比旧/新 `PermissionFile` 产生；初始 `with_permissions`/`prime_permissions` 不触发；相同权限重复同步不触发；`cmd` 不派发。
  - 载荷 `players` 只列**生效等级**变化的玩家（默认等级变化时 `default_changed=true`，未在列表中的玩家不逐条列出）；`event_field("text.value")` 得完整 JSON。
  - `atlas.permission_changed` 属 `ATLAS_EVENTS`（不是自定义事件），`attach_to_bus` 监听器数 12 内置 + 2 自有 + 1 兜底；`unregister_owner("atlas.plugins")` 返回 15。
- P5 玩家信息易错点：
  - UUID 来源是服务端工作目录的 `usercache.json`（`working_directory` 或节点目录），CLI 主循环最多每 1s 刷新一次；`cmd` 中为默认快照（`uuid:null`/`online:false`）。
  - 在线状态来自 `online_players` 快照（`handler: vanilla` 日志解析玩家加入/离开）；匹配大小写不敏感；`Snapshot.player_uuids` 以名称小写为键。
  - `player_info` 无权限要求；名称 1–32 字节且无空白/控制字符（否则 `-2`）；不提供玩家权限查询/处置（kick/ban 用 `server_write`）。
- P4 沙箱文件易错点：
  - 路径必须相对、`/` 分隔 1–8 段、每段 `[A-Za-z0-9_.-]` 且非 `.`/`..`；`file_write` 不允许空路径；`file_list("")` 表示根目录；`file_delete` 只能删文件（目录 `-2`，无递归删除）；读取 >1 MiB 返回 `-4`。
  - 配额在写入时统计整个 `files/` 目录：>512 文件或 >8 MiB 返回 `-5`；`file_write` 先写 `*.tmp` 再 rename；父目录自动创建。
  - 根目录来自 `with_data_dir`（`<node>/data/<id>/files/`）；未配置 data 目录返回 `-4`；`cmd` 与 `run` 均注入 `<node>/data`。
- P3 自定义事件易错点：
  - 事件名必须 1–64 字节 `[A-Za-z0-9_.:-]`，不得为内置 `mcdr.*` 或 `mcdr.`/`atlas.` 前缀；进程内最多 256 个，注册不随卸载回收；未注册即 `emit_event` 记 `event` 失败并丢弃。
  - `emit_event` 只是入队：由 `NodeController::drain_plugin_actions` 经 `runtime.bus.dispatch` 派发（`tick`/命令处理后）；`cmd` 不派发（仅提示）。
  - `EventBus` 兜底监听器只对非内置/非 `atlas.*` 事件生效（内置事件不会重复分发）；`SharedPluginHost::attach_to_bus` 与 CLI 打印各注册 1 个，`unregister_owner("atlas.plugins")` 返回值含兜底（+1）。
  - 自定义事件载荷是 `EventPayload::Text`（`event_field(text.value)`、payload 文本 `text:<payload>`）；`event_cancel` 仍只阻止后续插件；单轮最多派发 64 条（超出提示并丢弃）。
- P2 KV 易错点：
  - 数据目录只有 `with_data_dir` 后才可用；未配置时 `store_*` 返回 `-4`（CLI `run`/`cmd` 已注入 `<node>/data`）。
  - 键 `[A-Za-z0-9_.:-]{1,64}`；单值 ≤64 KiB；单插件 ≤256 键、总量 ≤1 MiB（超限 `-5`）；存储文件损坏/IO 失败 `-4`；文件不存在视为空。
  - 与 `config/<id>/config.yml` 独立；`PluginHost::with_data_dir` 仅设置运行时路径，不清空/创建文件（首次写入时创建）。
- P1 新能力易错点：
  - 周期任务在 `poll_timers` 里**先重排下一次**再执行回调（回调内 `cancel` 会移除下一次）；失败不会自动停周期任务；`schedule_every` interval 范围 `1..=86_400_000`。
  - `server_status`/`online_players` 读的是 `RuntimeSnapshot`：`run` 主循环每轮在 tick 前同步；`cmd` 为默认值；`start_server` 前读到旧值正常。
  - 生命周期事件：`plugin_loaded`/`plugin_unloaded` 在加载/卸载后派发（payload `plugin:<id>`）；`mcdr.mcdr_start` 只在 `run` 启动且事件转发就绪后经总线派发；`cmd` 不派发；自动禁用也会派发 `plugin_unloaded`（观察者可能被连带禁用）。
  - 事件时间 `event_time_ms` 仅事件回调内有效（外部 `-1`）；与 `now_ms` 不同（分发期间固定）。
- P0 新能力易错点：
  - `atlas.schedule` 在 `atlas_on_load` 中触发时插件尚未加入 `host.loaded`，`sync_tasks` 不能按 loaded 过滤（否则任务被丢）；未加载残留任务在 `poll_timers` 清理。
  - 定时任务只有控制循环 `tick`（`plugin_poll_timers`）才触发；`cmd` 不轮询；测试用 `host.clock_ms()` 推算 `poll_timers(base+delay)`。
  - `server_write`/`permission_set` 是队列：`run` 由 `NodeController::drain_plugin_actions` 写入 stdin / 落盘 `permission.yml`；`cmd` 由 `cmd_builtin` 直接落盘权限、server_write 报无服务端。
  - `gate.decide` 缺失时 `atlas_on_gate` 不会被调用；组合 gate 先问模块/默认 gate，插件只能追加拒绝；`gate`/`task` 失败进入 `event_failure_lines` 与 `!!help` 的“插件任务/裁决失败”摘要。
  - `event_cancel` 仅阻止**后续插件**收到事件；不撤销已执行的内置监听器/模块上报。
  - 失败记录持久化：`.atlas/state/plugin-failures.log`（每行 `stage\tplugin_id\tmessage`）；`historical_failure_count()` 区分历史，`run` 只对新增失败打印/上报；`cmd` 也会加载/追加。
  - 新增权限 `permission.write`/`gate.decide`（P0）、`storage.read`/`storage.write`（P2）、`files.read`/`files.write`（P4）、`http.request`（P9）、`rpc.call`/`rpc.export`（P10）、`files.external`（P12）、`system.read`（P16）在 `KNOWN_PERMISSIONS`（18 项）；改权限清单需同步 `crates/atlas-plugin/tests/plugin.rs` 数量断言与文档。
- `!!atlas pb` 不会执行插件 `!!pb`；`!!MCDR pb` 报未知命令；`@FOO`/`!!PB` 大小写敏感不匹配。
- 注册 `!!atlas`/`!!atlas foo`/`!!help`/`!!MCDR`/`!!mcdr` 必被拒并记 `stage="command"`；`!!status` 等现在允许注册。
- `!!help` 与 `plugin info` 的期望文案（等级格式 `需要 guest (0)`、插件 id 反引号、失败摘要行）已被测试锁定，改文案需同步测试+文档。
- `cmd` 不加载插件；测插件命令用 `run`/集成测试/harness。
- 改 `wasm.rs` ABI 导入表时，`default_runtime`/WAT 测试/`spike`/`examples/minimal-node/plugin.wasm`/文档 ABI 表都要同步；旧 ABI 5 参数导入必须保留（兼容旧插件）。
- `host.rs` 里 `RESERVED_MCDR_PREFIX` 是小写 `!!mcdr`，比较时用 `to_ascii_lowercase()`；不要把 `!!atlas*` 改成大小写不敏感（未规定）。
- 旧的 `!!atlas <插件命令>` 帮助行/补全不能回归（断言：`!!help` 无 `!!atlas pb：`；`!!atlas ` 补全无插件触发词）。
- `cargo fmt --all` 可能重排测试里长断言；提交前重新跑测试。
- 文档中的测试总数（493）在多处出现：`README.md`、`docs/USAGE.md`、`HANDOFF.md`，新增测试后统一更新。

## 9. 接手 30 分钟清单

1. `git log --oneline -5 && git status --short`；确认分支/未跟踪文件。
2. 跑 `cargo test --workspace`（应 493 通过）与 `python examples\minimal-node\walkthrough.py`（`WALKTHROUGH OK`）。
3. 读 §3 不变量与 §5 远端/发布流程（sha256 坑必读）。
4. 选一个 §6 任务，先写/改测试再改实现；涉及 ABI 时同步 WASM/SDK/WAT/文档四件套。
5. 完成后：`cargo fmt --all` → 全量测试 → walkthrough → 更新 README/USAGE/PLUGIN_DEV 计数与迁移说明 → 提交中文 commit → 同步 `target/push-sha256` 快照并 push。
6. 发布：按 §5 打 tag、建 pre-release、上传 zip、核对 SHA-256、清理凭据文件。

## 10. 最近一次大改（P28/P27/P26/P25/P24/P23/P22/P21/P20/P19/P18/P17/P16/P15/P13/P12/P11/P10/P9/P8/P7/P6/P5/P4/P3/P2/P1/P0 批次 + be873d6）摘要

**P39 Configuration Hub Phase 2（Minecraft Integration + 旧写路径收口，本轮）**：Discovery/组件检测/版本、10 个 Minecraft/权限内置 Schema、`atlas.permission` 注册与旧路径桥、Watcher（`run` 主循环）、Reload/Apply/mark_applied、`atlas.config.*` 事件接入 EventBus/打印（`config.watch` 门控）、CLI `discover`/`reload`/`apply`；测试 +45（atlas-config 82→86、CLI 133→136；合计 493）；`docs/CONFIG_HUB.md` Phase 2 章节。Phase 3–5 待实施（WASM Host API/API 1.1/旧 9 配置 API 委托/远程协议/生态适配器/多文件事务）。

**P38 Configuration Hub Phase 1（Config Core + CLI，本轮）**：新增 `atlas-config` crate（Provider/Schema/Registry/Service/权限判定/历史/备份/回滚/锁/原子写/脱敏/审计 sink）；新增 `atlas-cli config` 顶层命令（list/describe/get/set/patch/validate/diff/history/backup/rollback；JSON 输出/退出码）；`atlas.node`/`atlas.node_settings`/`atlas.runtime` 注册；`config.yml` 默认 `config_hub` 段；`docs/CONFIG_HUB.md`；测试 +46（atlas-config 44 + CLI e2e 2；合计 448）；Phase 2–5 待实施。

**P37 受限目录文件接口（FR-XS-12 M1 + FR-XS-25 文件限流，本轮）**：`file_interface.*`（白名单/上限/上传并发/超时）；`file.read/write/upload@v1` + 能力上报（`file.read@1`/`file.write@1`/`file.upload@1`）；白名单规范化 + 敏感分级；原子写 + 分片上传；复用 `remote_limits`；最终审计 `ok|error|denied`；测试 +9（file_interface 5 + CLI e2e 3 + link 1；合计 402）；文档 README/USAGE §3.1/§6/§8/§9/§11.38/FEATURE_GUIDE §4.1/§9/§14/§15/PLUGIN_DEV/HANDOFF。

**P36 异步事件监听器（FR-EVT-06 事件层，本轮）**：`EventBus` 异步监听器（`register_async`/`register_fallback_async`）；阻塞型事件按优先级等待异步完成、非阻塞 fire-and-forget；`DispatchReport` 异步统计；panic 隔离/异步错误合并；测试 +5（core 98；合计 393）；文档更新 README/USAGE §11.37/FEATURE_GUIDE §7/PLUGIN_DEV §7.1.1/HANDOFF；FR-XS-25 文件接口限流仍待 M1 文件接口。

**P35 服务端目录分离（本轮）**：`init` 创建 `<workdir>/server/`（幂等/冲突报错/Unix 0755）、新配置 `working_directory: server` 与启动命令示例；`Layout::server_dir`/`NodeError::Layout`/`fill_config_defaults` 保留旧配置空/缺失继承 cwd；`run`/`cmd` 共用解析；`server/` 不入插件扫描/清理/备份；测试 +6（core 93、cli 122 = 51 单元 + 71 集成，合计 388）；文档/示例/walkthrough 同步。

**P34 自治模式（FR-XS-23 节点侧，本轮）**：`autonomy.*` 心跳阈值 + 不可达超阈值进入自治（日志+指标）与恢复退出；`perm.apply@v1` 待应用最新覆盖/撤销优先/恢复补写；测试 +6（cli 119 = 51 单元 + 68 集成；合计 382）；文档更新 README/USAGE §3.1/§11.36/FEATURE_GUIDE §10.8/PLUGIN_DEV/HANDOFF。

**P33 远程指令滥用防护（FR-XS-25，本轮）**：`remote_limits.*`（按来源速率令牌桶 + 并发上限）；超限拒绝执行 + 审计 `denied` + `node.result@v1`（`NP.limit.*`）+ 日志；测试 +5（cli 113 = 47 单元 + 66 集成；合计 376）；文档更新 README/USAGE §3.1/§6/§11.35/FEATURE_GUIDE §3.1/§9/§15/PLUGIN_DEV/HANDOFF。

**P32 节点自监控（FR-CAP-04，本轮）**：`self_monitor.*`（内存/句柄/磁盘/队列深度）；超阈值写日志 + `node.resources@v1`（P2，沿用 FR-MGR-02 资源字段）；测试 +5（cli 108 = 44 单元 + 64 集成；合计 371）；文档更新 README/USAGE §3.1/§6/§11.34/FEATURE_GUIDE §10.7/PLUGIN_DEV/HANDOFF。

**P31 开发者模式边界（本轮）**：明确/测试「只控制开发工具可用性，不授权、不降安全」；新增 e2e 权限与签名策略回归、扩展调试口 401/缺 token/非回环断言；cli 103 = 40 单元 + 63 集成（合计 366）；文档同步 README/USAGE §11.33/FEATURE_GUIDE/PLUGIN_DEV/HANDOFF。

**P30 开发者模式（本轮）**：`developer_mode` 默认关闭；隐藏/禁用调试口、`plugin pack|sign|validate`、`migrate scan|precheck`；usage 隐藏、调用拒绝、调试口拒绝启动；运维/安全命令保留；测试 +4（cli 102 = 40 单元 + 62 集成；合计 365）；文档更新 README/USAGE §11.33/FEATURE_GUIDE/PLUGIN_DEV/HANDOFF。

**P29 迁移预检修复与稳定性（本轮）**：`now_ms` 纳入已知 host 导入表（54→55），修复导入时钟的插件被误报 high/阻塞升级；新增 `migrate` 回归测试（cli 98 = 38 单元 + 60 集成；合计 361）；`signature` 回环 HTTP 刷新重试与命中次数断言稳定化。

**P28 原生插件 API 版本化（FR-EVO-05，本轮）**：API 版本 1.0 + manifest `api_version`；同主版本且 minor ≤ 宿主才可加载；`migrate scan` 报不兼容；旧 ABI 弃用登记与 warn 告警；模板/示例加 `api_version`；测试 +3（plugin 104、cli 97，合计 360）；文档更新 README/USAGE §11.32/PLUGIN_DEV §13/HANDOFF。

**P27 健康与就绪探针（FR-OPS-07，本轮）**：独立回环端口 `/healthz`（存活）与 `/readyz`（就绪；含 server_running/plugins；退出流程 503）；默认关闭；测试 +3（cli 96 = 36 单元 + 60 集成；合计 357）；文档更新 README/USAGE §3.1/§11.31/PLUGIN_DEV §13/HANDOFF。

**P26 链路追踪标识（FR-OPS-08，本轮）**：`event.bridge@v1` 可选 `trace_id`；节点日志 `[bridge] ... (trace_id=...)`；审计条目可选 `trace_id`（历史哈希兼容；CSV 新列）；远程动作 trace=载荷 trace/event_id；测试 +2（cli 93 = 34 单元 + 59 集成；合计 354）；文档更新 README/USAGE §11.27/§11.30/PLUGIN_DEV §13/HANDOFF。

**P25 升级路径与升级前自检（FR-EVO-01，本轮）**：`upgrade check|plan|backup|rollback`（不自动升级进程）；自检配置 schema/插件/协议/布局；备份配置（可选 plugins）与 `backup.json`；原子回滚配置、插件保留旧目录；计划含回滚与清理清单；测试 +4（cli 91 = 32 单元 + 59 集成；合计 352）；文档更新 README/USAGE §11.29/PLUGIN_DEV §13/HANDOFF。

**P24 配置 schema 版本与迁移（FR-EVO-02，本轮）**：`schema_version`（config.yml/.atlas/node.yml）；自动 v0→v1 迁移 + 备份 + 原子替换；失败不破坏原文件；未来版本拒绝；`atlas-cli migrate config [--dry-run]`；测试 +4（core 90、cli 87，合计 348）；文档更新 README/USAGE §11.28/HANDOFF。

**P23 审计日志（FR-SEC-01，本轮）**：`logs/audit.log` + SHA-256 链 + 锚点轮转/保留期；run 审计控制台与远程动作、cmd 审计命令；`atlas-cli audit tail|verify|export`；测试 +4（cli 86 = 29 单元 + 57 集成；合计 344）；文档更新 README/USAGE §3.1/§11.27/PLUGIN_DEV §13/HANDOFF。

**P22 指标导出（FR-OPS-06，本轮）**：Prometheus `GET /metrics`（默认关闭；非回环需 token）；队列深度、事件延迟 p50/p90/p99、插件回调耗时、trap/重建/失败、日志吞吐、链路状态/重连/outbox；与日志上报独立；测试 +5（core 87、plugin 102、cli 82，合计 340）；文档更新 README/USAGE §3.1/§11.26/HANDOFF。

**P21 节点调试口（FR-XS-14，本轮）**：仅回环 + Bearer token 的只读 HTTP 调试接口（`/health` `/status` `/plugins` `/failures`）；默认关闭、显式配置；无 HTML/CORS/写操作；测试 +3（CLI 79 = 24 单元 + 55 集成；合计 335）；文档更新 README/USAGE §3.1/§11.25/HANDOFF。

**P20 迁移预检（FR-EVO-03，本轮）**：`atlas-cli migrate scan|precheck [--dir] [--plugins] [--output] [--strict]`；静态扫描原生/Python 插件，报告缺失依赖、未映射 API（`atlas.*`/Python MCDR API）、旧 ABI、未签名与禁用态；不加载插件/不启动服务端；测试 +3（CLI 76 = 22 单元 + 54 集成；合计 332）；文档更新 README/USAGE §11.24/PLUGIN_DEV §13/HANDOFF。

**P19 磁盘配额与清理（FR-CAP-03，本轮）**：`plugin_data_quota_mb`/`cache_quota_mb`/`cache_max_age_seconds`/`cache_cleanup_on_start`；数据目录写前配额（`-5`）；缓存年龄+LRU 清理；`atlas-cli storage stats|prune [--data-orphans]`；测试 +5（plugin 101、cli 73，合计 329）；文档更新 README/USAGE §3.1/§11.23/PLUGIN_DEV §13/HANDOFF。

**P18 签名信任根/吊销拉取缓存（FR-PLG-16，本轮）**：`config.yml` 签名键 + CLI `--revocation`/`--trust-cache-ttl`；URL 拉取与 `.atlas/cache/` 缓存/TTL/失效回退；信任+吊销合并；测试 +4（plugin 100、cli 69，合计 324）；文档更新 README/USAGE §5.5/§11.22/PLUGIN_DEV §10.3/HANDOFF。

**P17 manifest 沙箱配额（FR-PLG-15，本轮）**：manifest `limits`（6 字段，只能收紧）；按插件生效配额；超限 trap/拒绝并记录；测试 +3（plugin 97，合计 320）；文档更新 README/USAGE §11.21/PLUGIN_DEV §4.3/§8.4/HANDOFF。

**P16 系统信息（`sysinfo` 库，本轮）**：`atlas-plugin` 引入 `sysinfo = 0.31.4`（`system` 特性）；`atlas.sysinfo` + 权限 `system.read`（`KNOWN_PERMISSIONS` 18 项）；JSON：host/cpu（约 100ms 采样）/memory/uptime_seconds/load_average/processes/node；SDK `sysinfo()`；测试 +3（plugin 96、cli 69，合计 320）；文档更新 README/USAGE §11.20/PLUGIN_DEV §8.4/HANDOFF。

**P15 CBOR 结构化载荷（本轮）**：`EventPayload::Cbor`；`cbor_from_json`/`cbor_to_json`/`emit_event_cbor`；字段 `kind=cbor`/`cbor.hex`/`cbor.byte_length`；CBOR 模块迁至 `atlas-core::cbor`（link re-export）；SDK 同步；测试 +3（plugin 94、cli 68，合计 317）；文档更新 README/USAGE §11.19/PLUGIN_DEV §8.4/HANDOFF。

**P14 SDK 模板工程（本轮）**：`examples/plugin-template/` + 修复 SDK `PermissionLevel::as_u8`；玩家处置按需求文档不实现（无 `player_action`/`player.manage`）；测试合计 317。

**P11–P13 批次（本轮）**：P11 异步 HTTP（`http_request_async` + `atlas.http_response` + `service_background`）；P12 HTTPS（系统 curl）与沙箱外文件（`file_*_external` + `files.external` + `file_allowed_roots`）；P13 库插件（仅 `on_load`+`on_rpc`、依赖/热重载）；测试 +8（plugin 90、cli 66，合计 311）；文档更新 README/USAGE §11.14–§11.16/PLUGIN_DEV §8.4/HANDOFF。

**P10 插件间 RPC（本轮）**：`rpc_export`/`call_plugin`/`atlas_on_rpc`/`atlas.rpc_reply`（直接投递调用方）；新权限 `rpc.call`/`rpc.export`（`KNOWN_PERMISSIONS` 16 项）；控制循环 `service_rpc`（单轮 ≤32）；错误回复/失败提示；`rpc_methods` 加载/重载重置；SDK 封装 + `atlas_on_rpc!`；测试 +4（plugin 84、cli 64，合计 303）；文档更新 README/USAGE §11.13/PLUGIN_DEV §8.4/HANDOFF。

**P9 HTTP API（本轮）**：`atlas.http_request`（新权限 `http.request`，`KNOWN_PERMISSIONS` 14 项；明文 `http://`；`http_allowed_hosts` 允许列表；超时 5s；请求 ≤64 KiB、响应 ≤256 KiB；响应 JSON；错误码 `-2/-3/-4/-5/-6`）；CLI `run`/`cmd` 读取 `config.yml` 的 `http_allowed_hosts`；测试 +3（plugin 81、cli 63，合计 299）；文档更新 README/USAGE §11.12/PLUGIN_DEV §8.4/HANDOFF。

**P8 事件修改/全局取消（本轮）**：插件转发优先级 2000→500；`event_set_payload`/`event_set_info_message`；`event_cancel` 全局取消（`Event` 覆盖载荷/取消标记、`EventBus` 提前停止、`DispatchReport.cancelled`）；CLI 打印/日志采集读取 `effective_payload`；测试 +6（core 86、plugin 79、cli 62，合计 296）；文档更新 README/USAGE §11.11/PLUGIN_DEV §7/§8.4/HANDOFF。

**P7 失败策略增强（本轮）**：`FailurePolicy` 新增 `window_ms`/`backoff_ms`（默认 0）；`dispatch_event` 时间窗重置连续计数、自动禁用记录退避；`try_load` 退避期内拒绝重载、`info` 显示 `退避剩余`；host 测试 +2（plugin 76，合计 290）；文档更新 README/USAGE §11.10/PLUGIN_DEV §9.2/HANDOFF。

**P6 批次（权限变更事件，本轮）**：`atlas.permission_changed`（`ATLAS_EVENTS` 2 项）；`PluginHost::set_permissions` 检测 `PermissionFile` 变化并排队载荷（`prime_permissions` 初始不触发）；控制循环 `drain_plugin_actions` 经总线派发；测试 +2（plugin 74、cli 60，合计 288）；文档更新 README/USAGE §11.9/PLUGIN_DEV §8.4/HANDOFF。

**P5 原生能力批次（本轮）**：玩家信息 `player_info(name)` → `{"name","uuid","online"}`（无权限；`RuntimeSnapshot.player_uuids`，CLI 主循环每 ≤1s 刷新 usercache；在线状态来自快照）；夹具 `p5_player.wat`、`p5_features.rs`（1）、CLI e2e；测试 +2（plugin 73、cli 59，合计 286）；文档更新 README/USAGE §11.8/PLUGIN_DEV §8.4/HANDOFF。

**P4 原生能力批次（本轮）**：沙箱文件 API `file_write`/`file_read`/`file_delete`/`file_list`（权限 `files.read`/`files.write`，`KNOWN_PERMISSIONS` 13 项；根目录 `<node>/data/<plugin_id>/files/`；路径校验；单文件 ≤1 MiB、≤512 文件、总量 ≤8 MiB；`file_list` JSON 按名排序）；测试 +4（plugin 72、cli 58，合计 284）；文档更新 README/USAGE §11.7/PLUGIN_DEV §8.4/HANDOFF。

**P3 原生能力批次（本轮）**：自定义事件 `register_event`/`emit_event`（`event.listen`；`EventPayload::Text`；校验/限额/`event` 失败）；`EventBus::register_fallback` 兜底监听（自定义事件；内置不触发；`shared::attach_to_bus` 与 CLI 打印各注册一个；`unregister_owner` 13→14）；控制循环 `drain_plugin_actions` 派发自定义事件（单轮 ≤64，插件互发同轮循环）；`cmd` 不派发并提示；测试 +5（core 85、plugin 69、cli 57，合计 280）；文档更新 README/USAGE §11.6/PLUGIN_DEV §8.4/HANDOFF。

**P2 原生能力批次（本轮）**：插件私有 KV 存储 `store_get_json`/`store_set_json`/`store_delete`/`store_keys`（权限 `storage.read`/`storage.write`，`KNOWN_PERMISSIONS` 11 项）；`PluginHost::with_data_dir`/`set_data_dir`、CLI 注入 `<node>/data`；原子写 `<node>/data/<plugin_id>/store.json`；上限 256 键/64 KiB 单值/1 MiB 总量（`-5`）；测试 +3（plugin 66、cli 56，合计 275）；文档更新 README/USAGE §11.5/PLUGIN_DEV §8.4/HANDOFF。

**P1 原生能力批次（本轮）**：新增 `schedule_every`（周期任务，复用 `on_timer`/`cancel`）、`server_status`/`online_players`（`RuntimeSnapshot`，`run` 主循环每轮同步）、`event_time_ms`、生命周期事件派发（`mcdr.plugin_loaded`/`plugin_unloaded`/`mcdr_start`）；`PluginHost`/`SharedPluginHost` 新增 `set_runtime_snapshot`；CLI 启动派发 `mcdr_start`；测试 +4（plugin 64、cli 55，合计 272）；文档更新 README/USAGE §11.4/PLUGIN_DEV §8.4/HANDOFF。

**P0 原生能力批次（本轮）**：新增 `atlas.now_ms`、`server_write`、`permission_set`、`schedule`/`cancel` + `atlas_on_timer`、`atlas_on_complete`、`event_cancel`、`atlas_on_gate` + 权限 `gate.decide`、`config_get_json`/`config_set_json`/`config_remove`、失败记录持久化；`PluginControl` 新增 `plugin_take_server_writes`/`plugin_take_permission_updates`/`plugin_poll_timers`/`plugin_gate_decide`/`plugin_take_cancelled_events`；CLI 组合 gate、run 主循环历史失败计数、cmd 副作用落盘；测试 +11（core 84、plugin 61、cli 54，合计 268）；文档更新 README / USAGE §5.3.2 §11.3 / PLUGIN_DEV §8.4 / HANDOFF。

**`be873d6` 命令系统改造**：

内置根 `!!MCDR`→`!!atlas`（旧根失效）；插件命令自声明前缀（新 ABI `*_with_prefix`，旧 ABI 默认 `!!`）；`!!atlas` 命名空间隔离；保留命名空间 `!!atlas*`/旧 `!!MCDR*`/`!!help`；`!!help` 完整触发词+失败摘要；补全按 `!!`/`@`/`@@`；controller 路由、CLI 文案、示例（`!!ping`/`!!adm`、`!!hello`）、文档（USAGE §11、PLUGIN_DEV 附录 D）、测试（257）全部同步。历史提交：`9c25ea1`（player.observe + event.bridge + 失败回报）、`76e7e8d`（PLUGIN_DEV）、更早为各模块/链路增量。

---

## 附：P1 批次变更（2026-12-17 追加）

- 新增导入：`schedule_every`、`event_time_ms`、`server_status`、`online_players`（无新增权限；周期任务复用 `task.spawn`）。
- 生命周期事件：`mcdr.plugin_loaded`/`mcdr.plugin_unloaded`/`mcdr.mcdr_start` 已派发；`cmd` 不派发 `mcdr.mcdr_start`。
- 测试：272（core 84、link 67、plugin 64、sdk 2、cli 55）；新增 `p1_features.rs`（3）、CLI e2e 1、夹具 `p1_repeat.wat`/`p1_info.wat`/`event_logger.wat`/`minimal_listener.wat`。

---

## 附：P2 批次变更（2026-12-17 追加）

- 新增导入：`store_get_json`、`store_set_json`、`store_delete`、`store_keys`；新权限 `storage.read`/`storage.write`（`KNOWN_PERMISSIONS` 11 项）。
- 存储：`<node>/data/<plugin_id>/store.json`（JSON 对象，原子写；≤256 键、单值 ≤64 KiB、总量 ≤1 MiB；`-5` 配额）。
- 测试：275（core 84、link 67、plugin 66、sdk 2、cli 56）；新增 `p2_features.rs`（2）、CLI e2e `cmd_creates_plugin_kv_store_under_data_dir`、夹具 `p2_store.wat`。

---

## 附：P3 批次变更（2026-12-17 追加）

- 新增导入：`register_event`、`emit_event`（均需 `event.listen`；无新增权限，`KNOWN_PERMISSIONS` 仍 11 项）。
- 事件总线：`EventBus::register_fallback`；自定义事件同时走定向监听器与兜底监听器；内置/`atlas.*` 事件不走兜底。
- 测试：280（core 85、link 67、plugin 69、sdk 2、cli 57）；新增 `p3_features.rs`（3）、CLI e2e `run_custom_events_dispatch_through_bus`、core fallback 测试、夹具 `p3_events.wat`/`p3_events_bad.wat`。

---

## 附：P4 批次变更（2026-12-17 追加）

- 新增导入：`file_write`、`file_read`、`file_delete`、`file_list`；新权限 `files.read`/`files.write`（`KNOWN_PERMISSIONS` 13 项）。
- 存储：`<node>/data/<plugin_id>/files/`；相对路径 1–8 段；单文件 ≤1 MiB、≤512 文件、总量 ≤8 MiB；错误码 `-1`/`-2`/`-3`/`-4`/`-5`。
- 测试：284（core 85、link 67、plugin 72、sdk 2、cli 58）；新增 `p4_features.rs`（3）、CLI e2e `cmd_writes_plugin_sandbox_files`、夹具 `p4_files.wat`/`p4_files_bad.wat`。

---

## 附：P5 批次变更（2026-12-17 追加）

- 新增导入：`player_info(name)`（无新增权限，`KNOWN_PERMISSIONS` 仍 13 项）；`RuntimeSnapshot.player_uuids`（CLI 主循环 ≤1s 刷新 usercache）。
- 测试：286（core 85、link 67、plugin 73、sdk 2、cli 59）；新增 `p5_features.rs`（1）、CLI e2e `run_player_info_reads_usercache_and_online_list`、夹具 `p5_player.wat`。

---

## 附：P6 批次变更（2026-12-17 追加）

- 新增事件：`atlas.permission_changed`（`ATLAS_EVENTS` 现 2 项）；无新增导入/权限。
- `PluginHost::set_permissions` 生成载荷（`prime_permissions` 初始不触发）；`PluginControl::plugin_take_permission_events`；控制循环派发（≤32 条；`cmd` 不派发）。
- 测试：288（core 85、link 67、plugin 74、sdk 2、cli 60）；新增 `p6_features.rs`（1）、CLI e2e `run_emits_permission_changed_event`、夹具 `p6_permission.wat`。

---

## 附：P7 批次变更（2026-12-17 追加）

- `FailurePolicy`：新增 `window_ms`、`backoff_ms`（默认 0）；无新增 ABI/权限/导入。
- 时间窗：`dispatch_event` 失败时距上次失败超过窗口先清零；退避：`auto_disabled_until`、`try_load` 拒绝期内重载、`info` 显示 `退避剩余`。
- 测试：290（core 85、link 67、plugin 76、sdk 2、cli 60）；新增 host 测试 2 个（`failure_window_resets_count_outside_window`、`auto_disabled_plugin_respects_backoff_before_reload`）。

---

## 附：P8 批次变更（2026-12-17 追加）

- 插件转发/兜底优先级 2000→500；`Event` 增加覆盖载荷/取消标记（`effective_payload`/`set_payload`/`cancel`/`is_cancelled`）；`DispatchReport.cancelled`。
- 新导入：`event_set_payload`、`event_set_info_message`（均需 `event.listen`；无新增权限，`KNOWN_PERMISSIONS` 仍 13 项）；`event_cancel` 升级全局取消。
- 测试：296（core 86、link 67、plugin 79、sdk 2、cli 62）；新增 `p8_features.rs`（3）、CLI e2e 2、core 测试 1、夹具 `p8_modify`/`p8_payload`/`p8_cancel`。

---

## 附：P9 批次变更（2026-12-17 追加）

- 新增导入：`http_request`；新增权限 `http.request`（`KNOWN_PERMISSIONS` 14 项）；配置 `http_allowed_hosts`（默认空=全拒）；仅明文 `http://`。
- 测试：299（core 86、link 67、plugin 81、sdk 2、cli 63）；新增 `p9_features.rs`（2）、CLI e2e `cmd_http_allowed_hosts_from_config`。

---

## 附：P10 批次变更（2026-12-17 追加）

- 新增导入：`rpc_export`、`call_plugin`；新权限 `rpc.call`/`rpc.export`（`KNOWN_PERMISSIONS` 16 项）；可选导出 `atlas_on_rpc`；`atlas.rpc_reply` 直接投递调用方。
- 测试：303（core 86、link 67、plugin 84、sdk 2、cli 64）；新增 `p10_features.rs`（3）、CLI e2e `run_plugin_rpc_call_and_reply`、夹具 `p10_calc`/`p10_client`。

---

## 附：P11–P13 批次变更（2026-12-17 追加）

- P11：`http_request_async` + `atlas.http_response`（直接投递）+ `service_background`。
- P12：HTTPS（系统 curl）；`file_*_external` + `files.external`（`KNOWN_PERMISSIONS` 17 项）+ `file_allowed_roots`。
- P13：RPC-only 库插件；依赖加载；热重载重新导出。
- 测试：311（core 86、link 67、plugin 90、sdk 2、cli 66）；新增 `p11_features`（2）、`p12_features`（2）、`p13_features`（2）、CLI e2e 2、夹具 `p13_lib`/`p13_lib_v2`/`p13_client`。

---

## 附：P14 批次变更（2026-12-17 追加）

- SDK 模板：`examples/plugin-template/`；修复 SDK `PermissionLevel::as_u8`；wasm32 `cargo check` 通过。
- 玩家处置按需求文档（FR-EVT-07/架构 §7.1）不实现：无 `player_action`/`player.manage`；玩家权限查询用 `permission_level(player)`。
- 测试：当前合计 317（core 86、link 67、plugin 94、sdk 2、cli 68 = 18 单元 + 50 集成）。

## 附：P15 批次变更（2026-12-17 追加）

- `EventPayload::Cbor(Vec<u8>)`；新增 `cbor_from_json`/`cbor_to_json`/`emit_event_cbor`（无新增权限；`emit_event_cbor` 复用 `event.listen`）。
- CBOR 子集编解码迁至 `atlas-core::cbor`；`atlas-link::cbor` re-export 兼容。
- 测试：317 总计含 P15 增量；新增 `p15_features.rs`（2）、CLI e2e `run_cbor_custom_event_payload`、夹具 `p15_cbor`/`p15_reader`。
- 仍未做（按需求文档）：剩余（按需求文档）：FR-EVT-06 Python async def 映射（事件层异步监听器已落地 P36；Python 运行时 FR-HOST-02/FR-PLG-12 未实现）；FR-HOST-02/FR-PLG-12 Python 运行时与两类插件互操作；FR-XS-23 模块侧自治配合（节点侧自治模式已落地 P34；模块侧权限变更排队/跨服消息最终一致性不在本仓库）；`preference` 子命令与 Python 兼容；按需求文档（FR-EVT-07/架构 §7.1）不实现玩家处置；大 payload 现经句柄传递（满足 FR-PLG-09/AC-PLG-11，未用共享内存）。

---

## 附：P16 批次变更（2026-12-17 追加）

- 新增依赖：`sysinfo = 0.31.4`（`default-features = false, features = ["system"]`，离线缓存可用）。
- 新增导入 `sysinfo` + 权限 `system.read`（`KNOWN_PERMISSIONS` 18 项）；JSON：host/cpu/memory/uptime_seconds/load_average/processes/node；约 100ms 阻塞采样。
- 测试：当前 317（core 86、link 67、plugin 94、sdk 2、cli 68）；新增 `p16_features.rs`（2）、CLI e2e `run_sysinfo_host_api`、夹具 `p16_sysinfo.wat`。
- 仍未做（按需求文档）：剩余（按需求文档）：FR-EVT-06 Python async def 映射（事件层异步监听器已落地 P36；Python 运行时 FR-HOST-02/FR-PLG-12 未实现）；FR-HOST-02/FR-PLG-12 Python 运行时与两类插件互操作；FR-XS-23 模块侧自治配合（节点侧自治模式已落地 P34；模块侧权限变更排队/跨服消息最终一致性不在本仓库）；`preference` 子命令与 Python 兼容；按需求文档（FR-EVT-07/架构 §7.1）不实现玩家处置；大 payload 现经句柄传递（满足 FR-PLG-09/AC-PLG-11，未用共享内存）。

---

## 附：P17 批次变更（2026-12-18 追加）

- manifest 新增 `limits`（FR-PLG-15）：`memory_bytes`/`fuel_per_call`/`epoch_deadline_ticks`/`max_wasm_stack_bytes`/`max_handles`/`max_instances`；只能收紧，超过宿主上限/0/未知字段拒绝加载；`max_instances` 宿主上限 1。
- `WasmRuntime` 按插件保存生效配额并提供 `effective_config(id)`；实例化/`StoreLimits`/fuel/epoch/句柄检查使用生效值。
- 测试：当前 320（core 86、link 67、plugin 97、sdk 2、cli 68）；新增 `p17_features.rs`（3）、夹具 `p17_limits`/`p17_loop`。
- 仍未做（按需求文档）：见 HANDOFF §6 与 README/PLUGIN_DEV 的剩余列表。

---

## 附：P18 批次变更（2026-12-19 追加）

- FR-PLG-16：`config.yml` 增 `signature_policy`/`trust_file`/`revocation_file`/`trust_cache_ttl_seconds`；CLI `--trust`/`--revocation` 支持 URL，`--trust-cache-ttl`；`plugin validate` 支持 `--revocation`/`--cache-dir`/`--trust-cache-ttl`。
- URL 来源经 curl 拉取并缓存到 `.atlas/cache/{trust|revocation}-<fnv64>.txt`（`.meta` 记拉取时间），TTL 内命中缓存、超 TTL 重拉、失败回退旧缓存并告警、无缓存失败；信任+吊销合并（吊销优先）。
- 测试：当前 324（core 86、link 67、plugin 100、sdk 2、cli 69）；`signature.rs` +3、CLI e2e `run_signature_config_policy_and_trust_file`。
- 仍未做（按需求文档）：见 HANDOFF §6 与 README/PLUGIN_DEV 剩余列表。

---

## 附：P19 批次变更（2026-12-19 追加）

- FR-CAP-03：`config.yml` 增 `plugin_data_quota_mb`（单插件数据目录配额，默认 16，0=禁用）、`cache_quota_mb`（默认 32）、`cache_max_age_seconds`（默认 604800）、`cache_cleanup_on_start`（默认 true）。
- 单插件 `data/<id>/` 配额在 `file_write`/`store_set_json` 写前检查（超限 `-5`）；`.atlas/cache/`（含 `repo/` 预留）按年龄+mtime 最旧优先清理；新增 `atlas-cli storage stats|prune [--dir PATH] [--data-orphans]`；不自动删除插件数据。
- 测试：当前 329（core 86、link 67、plugin 101、sdk 2、cli 73 = 20 单元 + 53 集成）；新增 `p19_features.rs`（1）、`storage.rs` 单元（2）、CLI e2e（2）。
- 仍未做（按需求文档）：见 HANDOFF §6 与 README/PLUGIN_DEV 的剩余列表。

---

## 附：P20 批次变更（2026-12-19 追加）

- FR-EVO-03：`atlas-cli migrate scan [--dir PATH] [--plugins PATH] [--output FILE] [--strict]`（`precheck` 别名）；静态扫描插件目录，不加载插件、不启动服务端。
- 原生：manifest/依赖缺失与版本不符、WASM 导入表未映射/未知 host API（54 项已知 `atlas.*` 表）、旧 ABI、未签名（按 `signature_policy`）、`.disabled`；Python：MCDR 导入/API 识别（均未映射）、requirements 未验证、PLUGIN_METADATA、`.mcdr`/`.pyz` 打包插件。
- 测试：当前 332（core 86、link 67、plugin 101、sdk 2、cli 76 = 22 单元 + 54 集成）；新增 `migrate.rs` 单元（2）、CLI e2e `migrate_scan_report_strict_and_output_file`。
- 仍未做（按需求文档）：见 HANDOFF §6 与 README/PLUGIN_DEV 的剩余列表。

---

## 附：P21 批次变更（2026-12-19 追加）

- FR-XS-14：`config.yml` 增 `debug_http_enabled`（默认 false）、`debug_http_bind`（默认 `127.0.0.1:18765`，仅回环）、`debug_http_token` / `debug_http_token_file`；`run` 启动时启用并打印地址（不打印 token）。
- 只读 `GET /health` `/status` `/plugins` `/failures`；Bearer/X-Atlas-Token 鉴权（常量时间比较）；401/404/405/431；JSON + `no-store` + `nosniff`；无 HTML/CORS/写操作；主循环刷新快照。
- 测试：当前 335（core 86、link 67、plugin 101、sdk 2、cli 79 = 24 单元 + 55 集成）；新增 `debug_http.rs` 单元（2）、CLI e2e `run_debug_http_loopback_auth_and_status`。
- 仍未做（按需求文档）：见 HANDOFF §6 与 README/PLUGIN_DEV 的剩余列表。

---

## 附：P22 批次变更（2026-12-19 追加）

- FR-OPS-06：`metrics_enabled`（默认 false）、`metrics_bind`（默认 `127.0.0.1:18766`）、`metrics_token`/`metrics_token_file`；Prometheus 文本 `GET /metrics`；非回环必须 token。
- 指标：队列深度、事件分发延迟 p50/p90/p99（`EventBus`）、插件回调和耗时（`WasmRuntime` → `PluginHost::runtime_stats`）、trap/重建/失败、日志吞吐（5s 窗口）、链路状态/连接与重连/outbox/日志上报计数；独立于 FR-XS-16 日志上报。
- 测试：当前 340（core 87、link 67、plugin 102、sdk 2、cli 82 = 26 单元 + 56 集成）；新增 `metrics.rs` 单元（2）、`event.rs` 单元（1）、`p22_features.rs`（1）、CLI e2e `run_metrics_prometheus_endpoint`。
- 仍未做（按需求文档）：见 HANDOFF §6 与 README/PLUGIN_DEV 的剩余列表。

---

## 附：P23 批次变更（2026-12-19 追加）

- FR-SEC-01：`logs/audit.log`（JSONL + SHA-256 哈希链）；字段 ts/source/actor/principal/action/target/result/event_id/seq/prev_hash/hash；`audit_retention_days`（默认 30）、`audit_max_file_bytes`（默认 8 MiB）；轮转片段与 `audit.anchor`；写入失败仅告警不阻塞。
- 记录：`run` 控制台命令与模块远程动作（`remote.*`；actor=module、principal=atlas:module、result=accepted）；`cmd` 一次性命令。
- CLI：`atlas-cli audit tail|verify|export [--dir PATH] [--n N] [--format jsonl|csv] [--output FILE] [--since UNIX] [--until UNIX]`。
- 测试：当前 344（core 87、link 67、plugin 102、sdk 2、cli 86 = 29 单元 + 57 集成）；新增 `audit.rs` 单元（3）、CLI e2e `run_audit_log_verify_export_and_tamper`。
- 仍未做（按需求文档）：见 HANDOFF §6 与 README/PLUGIN_DEV 的剩余列表。

---

## 附：P24 批次变更（2026-12-19 追加）

- FR-EVO-02：`config.yml` 与 `.atlas/node.yml` 顶层 `schema_version`（当前 `CURRENT_CONFIG_SCHEMA=1`；缺失=0）；`NodeRuntime::load` 自动迁移（v0→v1 写入版本号，保留其余键）；备份 `<file>.bak.<unix_ts>` + 临时文件原子替换；失败保留原文件并清理；未来版本拒绝；`atlas-cli migrate config [--dir PATH] [--dry-run]`；`init` 默认模板与 `examples/minimal-node` 配置加 `schema_version: 1`。
- 测试：当前 348（core 90、link 67、plugin 102、sdk 2、cli 87 = 29 单元 + 58 集成）；新增 `migration.rs` 单元（3）、CLI e2e `migrate_config_legacy_dry_run_apply_and_auto_on_run`。
- 仍未做（按需求文档）：见 HANDOFF §6 与 README/PLUGIN_DEV 的剩余列表。

---

## 附：P25 批次变更（2026-12-19 追加）

- FR-EVO-01：`atlas-cli upgrade check|plan|backup|rollback`（不自动升级/替换进程）。
- `check`：config schema（待迁移 warn/未来 block）、plugins（复用 migrate scan；high block/medium warn）、protocol（1.0/v1；`--target-protocol`）、布局；block→1，`--strict` 下 warn→1。
- `plan`：脚本化步骤、回滚步骤、迁移期文件清理清单；`backup`：配置（可选 plugins）+ `backup.json`；`rollback`：原子恢复配置（可选恢复 plugins，先保留 `plugins.before-rollback.<ts>`）。
- 测试：当前 352（core 90、link 67、plugin 102、sdk 2、cli 91 = 32 单元 + 59 集成）；新增 `upgrade.rs` 单元（3）、CLI e2e `upgrade_check_backup_plan_and_rollback`。
- 仍未做（按需求文档）：见 HANDOFF §6 与 README/PLUGIN_DEV 的剩余列表。

---

## 附：P26 批次变更（2026-12-19 追加）

- FR-OPS-08：`event.bridge@v1` 载荷可选 `trace_id`（`[A-Za-z0-9_.:-]`、1–64 字节；非法忽略并告警）；跨服消息节点日志 `[bridge] <message> (trace_id=<id>)`（缺省 `event_id`）。
- 审计条目新增可选 `trace_id`（仅非空写入规范字段，历史日志哈希兼容；CSV 新列 `trace_id`；`audit verify` 覆盖）；远程动作 trace：跨服取载荷 trace（缺省 event_id），其余取 event_id；`audit export/tail` 显示。
- 测试：当前 354（core 90、link 67、plugin 102、sdk 2、cli 93 = 34 单元 + 59 集成）；新增 `audit` trace 单元（1）、`link` normalize 单元（1）；更新 audit CLI e2e CSV 表头。
- 仍未做（按需求文档）：见 HANDOFF §6 与 README/PLUGIN_DEV 的剩余列表。

---

## 附：P27 批次变更（2026-12-19 追加）

- FR-OPS-07：`health_enabled`（默认 false）、`health_bind`（默认 `127.0.0.1:18767`，仅回环）；独立端口；`GET /healthz`（存活）与 `GET /readyz`（就绪 200/503；含 server_running/server_pid/plugins；退出流程 503）；无鉴权/无 CORS/无写操作。
- 测试：当前 357（core 90、link 67、plugin 102、sdk 2、cli 96 = 36 单元 + 60 集成）；新增 `health.rs` 单元（2）、CLI e2e `run_health_and_readiness_probes`。
- 仍未做（按需求文档）：见 HANDOFF §6 与 README/PLUGIN_DEV 的剩余列表。

---

## 附：P28 批次变更（2026-12-20 追加）

- FR-EVO-05：`PLUGIN_API_MAJOR=1`/`PLUGIN_API_MINOR=0`/`PLUGIN_API_VERSION="1.0"`；SDK `ATLAS_PLUGIN_API_VERSION`；manifest 可选 `api_version`（缺失按 1.0）；`check_plugin_api_version` 在主版本不同/minor 更高时拒绝加载；`migrate scan` 报 high。
- 弃用流程：`DEPRECATED_HOST_IMPORTS`（`register_command`、`set_command_args`，自 1.0 弃用、计划 2.0 移除）；加载时写入 warn 日志（仍可加载执行）；模板/示例 manifest 声明 `api_version: "1.0"`。
- 测试：当前 360（core 90、link 67、plugin 104、sdk 2、cli 97 = 37 单元 + 60 集成）；新增 `p28_features.rs`（2）、`migrate` 单元（1）；`wasm_command_args_registration` 过滤弃用日志；`signature` HTTP 测试刷新步骤重试（消除偶发失败）。
- 仍未做（按需求文档）：见 HANDOFF §6 与 README/PLUGIN_DEV 的剩余列表。

---

## 附：P29 批次变更（2026-12-20 追加）

- `migrate`：`KNOWN_HOST_IMPORTS` 补入 `now_ms`（54→55），修复 `atlas.now_ms` 被误报未映射（high）/使 `upgrade check` 误判阻塞的问题；新增回归测试 `scan_recognizes_now_ms_as_known_host_import`。
- `signature` 测试：`fetch_for_test` 重试直到 `Fetched`（容忍回环 HTTP 瞬时失败触发 `StaleFallback`）；命中次数断言改为相对增量，消除偶发失败。
- 测试：当前 361（core 90、link 67、plugin 104、sdk 2、cli 98 = 38 单元 + 60 集成）。
- 文档：README/USAGE §11.24/HANDOFF 的已知导入数与测试计数同步。

---

## 附：P30 批次变更（2026-12-20 追加）

- 开发者模式：`config.yml` `developer_mode`（默认 false）；`--developer-mode`（全局参数）/`ATLAS_DEVELOPER_MODE=1` 覆盖；`init` 默认配置含 `developer_mode: false`。
- 关闭时隐藏并禁用：`debug_http_*` 调试口（配置即启动失败）、`plugin pack|sign|validate`、`migrate scan|precheck`；`usage` 不列出、调用退出 2；保留 `init/run/cmd`、游戏内/控制台 `plugin` 命令、`storage`、`migrate config`、`audit`、`upgrade`、`metrics`、`health`。
- 测试：当前 365（core 90、link 67、plugin 104、sdk 2、cli 102 = 40 单元 + 62 集成）；新增 `developer.rs` 单元（2）、CLI e2e `developer_mode_hides_and_gates_dev_tools`、`developer_mode_gates_debug_http_interface`；既有开发工具测试与 walkthrough 加 `--developer-mode`；`upgrade plan` 验证步骤改为 `upgrade check`。
- 文档：README、USAGE §3.1/§11.25/§11.33、FEATURE_GUIDE、PLUGIN_DEV、HANDOFF；`examples/minimal-node/README.md` 同步。

---

## 附：P31 批次变更（2026-12-20 追加）

- 边界明确：开发者模式仅控制开发工具/调试口可用性；不授予 admin/owner、不改变 `--as-player`、不降低 `signature_policy`/调试口 token/回环/审计/沙箱要求；权限/签名/鉴权/审计路径不读取 `developer_mode`。
- 测试：当前 366（core 90、link 67、plugin 104、sdk 2、cli 103 = 40 单元 + 63 集成）；新增 CLI e2e `developer_mode_grants_no_privileges_and_keeps_signature_policy`；扩展 `developer_mode_gates_debug_http_interface`（无/错 token 401、缺 token、非回环绑定）。
- 文档：README、USAGE §11.33、FEATURE_GUIDE、PLUGIN_DEV、HANDOFF 同步边界说明与计数；`developer.rs` 与默认配置注释注明安全边界。

---

## 附：P32 批次变更（2026-12-20 追加）

- FR-CAP-04：`config.yml` `self_monitor.*`（enabled 默认 true；interval 10s、memory 512MB、handles 4096、disk 2048MB、queue 800；0=关闭该项）；采样 `memory_rss_bytes`/`handle_count`/`disk_used_bytes`/`log_report_queue_depth`/`link_outbox_depth`（沿用 FR-MGR-02 资源占用字段）；超阈值写控制台 + `logs/MCDR.log` 并上报 `node.resources@v1`（P2、可丢弃、`idempotency_key=node.resources:<event_id>`）。
- 字段/边界：`disk_used_bytes` 仅统计 `logs/`+`data/`+`.atlas/`；平台不可采集字段省略并跳过；不新增能力标识、不写审计；`--link` 之外仅写日志。
- 测试：当前 371（core 90、link 67、plugin 104、sdk 2、cli 108 = 44 单元 + 64 集成）；新增 `self_monitor.rs` 单元（3）、`link.rs` 资源信封单元（1）、CLI e2e `run_self_monitor_logs_and_reports_resources_when_exceeded`；既有链路 e2e 允许列表加 `node.resources@v1`。
- 文档：README、USAGE §3.1/§6/§11.34、FEATURE_GUIDE §3/§9/§10.7/§15、PLUGIN_DEV、HANDOFF。

---

## 附：P33 批次变更（2026-12-20 追加）

- FR-XS-25（远程指令部分）：`config.yml` `remote_limits.*`（enabled 默认 true；rate_per_second 20、burst 40、max_concurrent 32；0=关闭对应限制）；按来源（当前 `module`）令牌桶限速 + 并发上限（当前动作 + 队列待执行）；超限不执行，审计 `result="denied"`、`[MCDR] 远程指令被拒绝：...`、`node.result@v1` 失败（`NP.limit.rate_limited`/`NP.limit.concurrency_exceeded`，`source.component=limit`）。
- 实现：`remote_limits.rs`（配置/RejectReason/令牌桶/并发）；`link.rs` `pending_actions` 计数（`try_recv_action` 递减、发送失败回滚）；`main.rs` 受理前判定。
- 测试：当前 376（core 90、link 67、plugin 104、sdk 2、cli 113 = 47 单元 + 66 集成）；新增 `remote_limits` 单元（3）、CLI e2e `run_remote_rate_limit_rejects_and_audits`、`run_remote_concurrency_limit_rejects_and_audits`。
- 范围：模块文件接口（file.read/write/upload@1）属 M1 未实现；插件 `atlas.file_*` 走沙箱权限/配额；限流状态在内存、重启清零。
- 文档：README、USAGE §3.1/§6/§11.35、FEATURE_GUIDE、PLUGIN_DEV、HANDOFF。

---

## 附：P34 批次变更（2026-12-20 追加）

- FR-XS-23（节点侧）：`config.yml` `autonomy.*`（enabled 默认 true；offline_downgrade_seconds 300；heartbeat interval/degraded/offline 10/30/90 → `LinkOptions.heartbeat`）；不可达累计超阈值进入自治（`[MCDR] …进入自治模式`、`atlas_autonomy_mode=1`、`atlas_autonomy_offline_seconds`），恢复 online 退出；`[autonomy] 心跳降级/离线` 日志。
- 权限待应用：`PendingPermissions` 仅保留最新 `perm.apply@v1`（覆盖计数），写入失败约 500ms 重试补写；成功回报 `perm.written@v1`；整表覆盖 → 撤销优先；加载生效仍靠 reload/重启。
- 范围映射：远程指令积压/丢弃 → `remote_limits`（P33）；跨服消息缓冲/溢出 → outbox（P0/P1/P2）与日志队列；节点不另设第二套缓冲；模块侧离线排队/最终一致性不在本仓库。
- 测试：当前 382（core 90、link 67、plugin 104、sdk 2、cli 119 = 51 单元 + 68 集成）；新增 `autonomy` 单元（4）、CLI e2e `run_autonomy_mode_enters_after_unreachable_threshold` / `run_perm_apply_latest_snapshot_wins_and_revokes`；`metrics` 渲染测试补充自治指标。
- 文档：README、USAGE §3.1/§6/§11.36、FEATURE_GUIDE §3.1/§9/§10.8/§15、PLUGIN_DEV、HANDOFF。

---

## 附：P35 批次变更（2026-12-20 追加）

- 布局：`<workdir>/server/` 为 Minecraft 服务端工作目录；Atlas 配置/插件/日志/数据仍在根目录。
- `init`：创建 `server/`（幂等、不覆盖/不删文件、`server` 为文件时明确报错且不部分初始化、Unix 新建尽量 0755）；输出清单加 `server:`；不下载/不安装/不改 `eula.txt`。
- 配置：`DEFAULT_CONFIG_YAML` 默认 `working_directory: server` + 示例启动命令注释 `java -Xmx2G -jar server.jar nogui`；`server_start_command` 仍默认空；`fill_config_defaults` 保留旧配置缺失 `working_directory` 不迁移（`NodeRuntime::load` 与 `!!atlas reload config` 共用）；空/缺失保持继承 cwd。
- 服务端启动：`run`/`cmd` 共用 `NodeRuntime::server_process_config()`（相对 `<workdir>`、绝对原样）；子进程 cwd 默认 `<workdir>/server/`；stdin 停止命令行为不变。
- 边界：`server/` 不进插件扫描、`data/` 配额/孤儿清理、upgrade 备份/清理；`logs/`/`audit.log`/`plugins/`/`data/`/`.atlas/` 位置不变。
- 测试：当前 388（core 93、link 67、plugin 104、sdk 2、cli 122 = 51 单元 + 71 集成）；新增 core 测试（init 幂等/冲突/working_directory 解析与旧兼容）、CLI e2e（init server/ 与 idempotent/prune、冲突报错、run cwd=server/）；`examples/minimal-node` 与 `walkthrough.py` 同步（`WALKTHROUGH OK`）。
- 文档：README、USAGE §2.1/§2.2/§3.1/§8/§9、FEATURE_GUIDE §1.2/§1.3/§2/§4.1/§6/§11.1/§11.3/§13/§14、PLUGIN_DEV、HANDOFF。

---

## 附：P36 批次变更（2026-12-20 追加）

- FR-EVT-06（事件层）：`EventBus::register_async`/`register_fallback_async`/`async_listener_count`；异步监听器独立线程执行，优先级/注册顺序/owner 注销同同步；阻塞型事件（`dispatch` 自动/`dispatch_blocking` 强制）按优先级等待异步监听器完成（修改/取消可见、不提前放行）；非阻塞事件 fire-and-forget；panic 隔离，`async_errors` 经 `pending_errors`/`take_errors` 合并；`DispatchReport` 新增 `async_started`/`async_awaited`/`async_pending`。
- 边界：原生 WASM 插件回调仍同步、阻塞型事件仍只走 gate；Python `async def` 映射依赖 FR-HOST-02/FR-PLG-12 运行时（未实现）；FR-XS-25 文件接口限流已随 P37 落地（见 P37 附录；复用 `remote_limits` + 最终审计）。
- 测试：当前 393（core 98、link 67、plugin 104、sdk 2、cli 122 = 51 单元 + 71 集成）；新增 `crates/atlas-core/tests/event.rs` 5 个异步监听器测试；既有 `DispatchReport` 字面量更新。
- 文档：README、USAGE §9/§11.37、FEATURE_GUIDE §7/§14/§15、PLUGIN_DEV §7.1.1、HANDOFF。

---

## 附：P37 批次变更（2026-12-20 追加）

- FR-XS-12 M1：受限目录文件接口——白名单（`file_interface.allowed_roots`，规范化 + 符号链接/`..` 校验）、列目录/读取（`file.read@v1` → `query.answer@v1`）、原子写（`file.write@v1` → `node.result@v1`）、分片上传（`file.upload@v1` begin/chunk/finish/abort → `node.result@v1`，顺序 offset、并发会话、超时/中止清理、`finish` 原子替换）；敏感分级（secret 拒绝 / sensitive 标记）；能力仅启用且白名单有效时上报（`file.read@1`/`file.write@1`/`file.upload@1`）；读/写/分片上限夹取 1–512 KiB；`max_upload_bytes` 64 MiB；`max_concurrent` 2。
- FR-XS-25 文件部分：文件请求复用 `remote_limits` 按来源限流/并发（超限 `NP.limit.*` + 审计 denied + 读回 query.answer 失败）；上传会话并发上限；每条文件请求只记最终审计（`remote.file.read|write|upload`，`ok|error|denied`）。
- 边界：不提供删除/重命名/移动；模块侧权限组交集/用户身份在模块侧；节点崩溃可能残留隐藏临时文件；能力在 Hello 时确定（改配置需重启）；小文件上限受 1 MB 帧限制。
- 测试：当前 402（core 98、link 67、plugin 104、sdk 2、cli 131 = 57 单元 + 74 集成）；新增 `file_interface` 单元 5、CLI e2e 3、link 能力单测 1。
- 文档：README、USAGE §3.1/§6/§8/§9/§11.38、FEATURE_GUIDE §4.1/§9/§14/§15、PLUGIN_DEV §13、HANDOFF。

---

## 附：P38 批次变更（2026-12-20 追加）

- 新增 crate `atlas-config`（Phase 1 Config Core）：`ConfigService` 同步 API；Provider（YAML 自研保留原文子集 + 最小编辑、JSON span 最小编辑、TOML `toml_edit`、Properties 自研、Runtime 只读、Custom 接口）；Schema（类型/约束/pattern 子集/enum/nullable/optional/default/default_source/read_only/secret/restart_required/reload_strategy/additional_properties）；Registry（`atlas.node`/`atlas.node_settings`/`atlas.runtime`）；权限判定（Principal、旧权限仅本插件、细粒度类别、保护 ID、secret、`ConfigGrant` 路径匹配、`RemoteConfigPolicy`）；revision/内容 hash/`state.json`；历史/快照/手动备份/回滚/diff；原子写（临时+fsync+rename+Unix 目录同步、磁盘空间检查、符号链接/越界拒绝）；跨进程锁文件；外部修改检测与 `refresh`；secret 脱敏；`ConfigAuditSink`/事件结构。
- `atlas-cli config`：`list/describe/get/set/patch/validate/diff/history/backup/rollback`（`--dry-run`/`--expected-revision`/`--output json`/`--category`/`--path`/`--file`/`--from`/`--to`/`--limit`/`--revision`/`--raw`/`--json-value`）；只调 ConfigService；审计接 `AuditLog`；JSON 信封/退出码/外部变更 stderr 提示。
- 配置：`DEFAULT_CONFIG_YAML` 新增 `config_hub` 段（`remote.enabled=false`、`unvalidated_write=false`、`require_backup=true` 等）；`schema_version` 保持 1；旧配置缺失按默认。
- 文档：新增 `docs/CONFIG_HUB.md`；更新 README、USAGE §2.1/§3.1/§6/§8/§9/§11.39、FEATURE_GUIDE §4.1/§10.9/§14/§15、PLUGIN_DEV、HANDOFF。
- 测试：P38 时 448（core 98、link 67、plugin 104、sdk 2、cli 133 = 57 单元 + 76 集成、atlas-config 44 = 38 单元 + 6 集成）；新增 CLI e2e 2；`walkthrough.py` OK。
- 未实现/边界：Minecraft 发现与组件 Schema、Watcher/Reload/Apply、旧写路径收口（Phase 2）；WASM Host API/API 1.1/新权限与 grants/事件（Phase 3）；远程协议/Principal/Scope/幂等/限流（Phase 4）；Mod/Plugin Provider/模板/多节点同步（Phase 5）；`NodeRuntime::load` 尚未收口（过渡限制）。

---

## 附：P39 批次变更（2026-12-20 追加）

- 新增 `crates/atlas-config/src/discovery.rs`（发现：server/legacy/extra roots、排除、上限、组件检测/版本、稳定 ID）与 `crates/atlas-config/src/minecraft.rs`（10 个内置 Schema）；`builtins::builtin_schema` 委托。
- `ConfigService` 新增：`discover`、`watch_tick`、`apply_text`、`reload`、`apply`、`mark_applied`（Reload/Restart/Startup）、`update_runtime_snapshot`；初始 `applied_revision=1`；外部变更与上一快照 diff（注释变更不置 pending）、外部删除 `NotFound`、外部恢复清 `ParseError`；Properties 扁平键 secret/diff 脱敏修复；`atlas.permission` 注册 + Schema；`config_hub.discovery/watch/reload` 默认配置段与 Schema；`config_hub.*` 为 `none` 策略。
- `atlas-core`：`hub.rs`（`ConfigHubBridge` trait + legacy identity 映射）；`NodeRuntime::load_with_config_backend`/`persist_permission_text`/`prepare_config_text`/`read_permission_text`/`mark_node_config_reloaded`；`builtin.rs` `save_permissions`/`reload_config`/`reload_permission` 经桥；`controller.rs` 插件 `permission_set` 经桥；`events::CONFIG_EVENTS` + `ATLAS_EVENTS`（12）；`atlas-plugin` `host::dispatch_event` 对 `atlas.config.*` 做 `config.watch` 门控；`DEFAULT_CONFIG_YAML` 新增 discovery/watch/reload 默认段。
- `atlas-cli`：`hub_bridge.rs`（`AtlasConfigBridge`、`QueueAuditSink`、`open_hub_bridge`、`apply_permission_push` Hub 版）；`run`/`cmd` 改用 `load_with_config_backend`；`run` 主循环 watcher + `atlas.runtime` 刷新 + 审计队列刷入 + 事件派发；`perm.apply@v1`/`PendingPermissions::retry_with` 经 Hub；`config discover/reload/apply`；`audit`/`perm.*` 行为与消息保持。
- 文档：新增 `docs/CONFIG_HUB.md` §2.12–§2.19（Phase 2 行为、发现/Schema/Watcher/Reload-Apply/旧路径/CLI/事件/兼容性）；更新 README、USAGE（§3.1/§6/§8/§9/§11.40）、FEATURE_GUIDE（§4.1/§10.10/§14/§15）、PLUGIN_DEV、HANDOFF。
- 测试：当前 **493**（core 98、link 67、plugin 104、sdk 2、cli 136 = 57 单元 + 79 集成、atlas-config 86 = 38 单元 + 48 集成）；Phase 2 新增 45（discovery 22、minecraft_schema 16、phase2 4、CLI e2e 3）；`walkthrough.py` OK。
- 未实现/边界：WASM Host API/API 1.1/新权限与 grants/`config.watch` 事件投递/旧 9 配置 API 委托；远程协议/Principal/Scope/幂等/超时/取消/限流；Mod/Plugin Provider、组件专用适配器、自定义 Schema/模板、多节点同步、多文件事务、运行时写；绝对/outside-workdir 发现根；自动重启/重载（`apply --restart` 离线仅请求）；`permission.yml` 旧路径非语义注释不保留；`workdir/config/**` 与插件私有配置重叠待 Phase 3 去重。
