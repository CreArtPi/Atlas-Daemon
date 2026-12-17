;; Atlas 最小示例插件（WAT 源；生成 plugin.wasm：
;;   cargo run -p atlas-plugin --example wat2wasm -- examples/minimal-node/plugins/demo/plugin.wat examples/minimal-node/plugins/demo/plugin.wasm）
;;
;; 演示（全部使用 atlas 命名空间 host API）：
;; - config_get/config_set：读取 `greeting`（缺失时写默认值 `hello from config`）并打印到控制台；
;; - register_command（旧 ABI，默认前缀 `!!`）：注册 `!!ping`（level 0）与 `!!adm`（level 3）；
;;   完整触发词 = prefix + name；新插件请用 `register_command_with_prefix` / SDK 显式前缀；
;; - atlas_on_event：每个事件写一条 `event-ok` 日志；
;; - atlas_on_command：写 `cmd-ok` 日志并回复 `pong from atlas example`。
(module
  (import "atlas" "config_get" (func $config_get (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "config_set" (func $config_set (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "register_command" (func $register_command (param i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "ping")
  (data (i32.const 8) "reply pong")
  (data (i32.const 24) "adm")
  (data (i32.const 32) "admin only")
  (data (i32.const 48) "greeting")
  (data (i32.const 64) "hello from config")
  (data (i32.const 88) "pong from atlas example")
  (data (i32.const 120) "event-ok")
  (data (i32.const 136) "cmd-ok")
  (func (export "atlas_on_load") (result i32)
    (local $len i32)
    ;; 读 greeting；不存在（-1）时写默认值，已存在则保留用户配置。
    i32.const 48
    i32.const 8
    i32.const 160
    i32.const 64
    call $config_get
    i32.const 0
    i32.lt_s
    if
      i32.const 48
      i32.const 8
      i32.const 64
      i32.const 17
      call $config_set
      drop
    end
    ;; 再读一次并打印配置值（示例：把配置值输出到控制台 → [plugin:demo] ...）。
    i32.const 48
    i32.const 8
    i32.const 160
    i32.const 64
    call $config_get
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 0
      i32.const 160
      local.get $len
      call $log
      drop
    end
    ;; 注册 `!!atlas ping`（guest 0）与 `!!atlas adm`（admin 3）。
    i32.const 0
    i32.const 4
    i32.const 8
    i32.const 10
    i32.const 0
    call $register_command
    drop
    i32.const 24
    i32.const 3
    i32.const 32
    i32.const 10
    i32.const 3
    call $register_command
    drop
    i32.const 0)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0
    i32.const 120
    i32.const 8
    call $log
    drop
    i32.const 0)
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 0
    i32.const 136
    i32.const 6
    call $log
    drop
    i32.const 88
    i32.const 23
    call $reply
    drop
    i32.const 0))
