//! atlas-core：节点宿主核心。
//!
//! 职责见《Atlas-MCDR-rust》§3.7：进程接管、日志解析、事件、命令树、权限、配置存储、任务调度、插件生命周期。
//!
//! 当前已落地（均含测试）：
//! - [`process`]：子进程接管、stdin 并发写、stdout/stderr 行读取、进程树终止（S0 第 1 条线验证后迁入）；
//! - [`log`]：UTF-8/GBK 逐行混合解码与日志行解析；
//! - [`event`]：事件总线，内置事件、优先级、阻塞型事件、异常隔离与按 owner 注销；
//! - [`permission`]：0–4 权限等级与 permission.yml 解析/渲染；
//! - [`command`]：命令树（字面量/参数节点/权限/补全）；
//! - [`config`]：MCDR 风格 YAML 子集的配置解析、默认值补齐与渲染；
//! - [`node`]：节点运行时骨架（目录布局、配置/权限加载、服务端进程→日志→事件派发）；
//! - [`builtin`]：`!!atlas` 内置命令树与执行（status/reload/permission/help；服务端控制命令产出 [`builtin::ServerCommand`]）；
//! - [`controller`]：节点服务端控制循环（长驻接管服务端、控制台输入、`!!atlas server start/stop/restart/kill/exit`、停止/退出前 gate）。
//!
//! 尚未实现：任务调度、插件生命周期、游戏内聊天命令解析、`atlas-cli run` 尚未切换到控制循环。

pub mod builtin;
pub mod cbor;
pub mod command;
pub mod config;
pub mod controller;
pub mod event;
pub mod hub;
pub mod log;
pub mod migration;
pub mod node;
pub mod permission;
pub mod plugin;
pub mod process;
