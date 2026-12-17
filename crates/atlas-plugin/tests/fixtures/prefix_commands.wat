;; 前缀插件命令测试夹具（新 ABI：`register_command_with_prefix` / `set_command_args_with_prefix`）。
;;
;; 注册：
;; - `!!pb`（prefix `!!` + name `pb`，guest 0）
;; - `!!here`（prefix `!!` + name `here`，guest 0）
;; - `@foo`（prefix `@` + name `foo`，user 1；参数规格 `<who:Alice|Bob> [times:1|2|3]`）
;; - `@@bar`（prefix `@@` + name `bar`，helper 2）
;; 并尝试注册保留命名空间（均应被宿主拒绝并记 `stage="command"`）：
;; - `!!atlas`（prefix `!!` + name `atlas`）
;; - `!!help`（prefix `!!` + name `help`）
;; - `!!mcdr`（prefix `!!` + name `mcdr`，旧根保留不分大小写）
;; - `!!MCDRx`（prefix `!!MCDR` + name `x`）
;;
;; 命令回调：把完整触发词写入插件日志（`[plugin:<id>] !!pb` 等，证明触发词完整传入），
;; 并把参数原文回复（无参数时回复 `ok`）。
(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "set_command_args_with_prefix"
    (func $set_args (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "handle_read" (func $handle_read (param i64 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 2)

  ;; 前缀 / 名称 / 描述
  (data (i32.const 0) "!!")
  (data (i32.const 4) "pb")
  (data (i32.const 8) "players bridge")
  (data (i32.const 24) "here")
  (data (i32.const 32) "here now")
  (data (i32.const 40) "@")
  (data (i32.const 44) "foo")
  (data (i32.const 48) "at foo")
  (data (i32.const 56) "@@")
  (data (i32.const 60) "bar")
  (data (i32.const 64) "double at bar")
  ;; 保留命名空间尝试
  (data (i32.const 80) "atlas")
  (data (i32.const 88) "d")
  (data (i32.const 92) "help")
  (data (i32.const 100) "mcdr")
  (data (i32.const 108) "!!MCDR")
  (data (i32.const 116) "x")
  ;; `@foo` 参数规格（29 字节）
  (data (i32.const 128) "<who:Alice|Bob> [times:1|2|3]")
  ;; 无参数时的回复
  (data (i32.const 180) "ok")

  (func (export "atlas_on_load") (result i32)
    ;; !!pb（level 0）
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 2
    i32.const 8
    i32.const 14
    i32.const 0
    call $register
    drop
    ;; !!here（level 0）
    i32.const 0
    i32.const 2
    i32.const 24
    i32.const 4
    i32.const 32
    i32.const 8
    i32.const 0
    call $register
    drop
    ;; @foo（level 1）
    i32.const 40
    i32.const 1
    i32.const 44
    i32.const 3
    i32.const 48
    i32.const 6
    i32.const 1
    call $register
    drop
    ;; @@bar（level 2）
    i32.const 56
    i32.const 2
    i32.const 60
    i32.const 3
    i32.const 64
    i32.const 13
    i32.const 2
    call $register
    drop
    ;; 保留：!!atlas（prefix !! + name atlas）
    i32.const 0
    i32.const 2
    i32.const 80
    i32.const 5
    i32.const 88
    i32.const 1
    i32.const 0
    call $register
    drop
    ;; 保留：!!help（prefix !! + name help）
    i32.const 0
    i32.const 2
    i32.const 92
    i32.const 4
    i32.const 88
    i32.const 1
    i32.const 0
    call $register
    drop
    ;; 保留：!!mcdr（旧根保留，不分大小写）
    i32.const 0
    i32.const 2
    i32.const 100
    i32.const 4
    i32.const 88
    i32.const 1
    i32.const 0
    call $register
    drop
    ;; 保留：!!MCDRx（prefix !!MCDR + name x）
    i32.const 108
    i32.const 6
    i32.const 116
    i32.const 1
    i32.const 88
    i32.const 1
    i32.const 0
    call $register
    drop
    ;; @foo 参数规格
    i32.const 40
    i32.const 1
    i32.const 44
    i32.const 3
    i32.const 128
    i32.const 29
    call $set_args
    drop
    i32.const 0)

  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    (local $name_len i32)
    (local $args_len i32)
    ;; 触发词 → 256..320；写插件日志（`[plugin:<id>] !!pb` 等）。
    local.get 0
    i32.const 0
    i32.const 256
    i32.const 64
    call $handle_read
    local.set $name_len
    local.get $name_len
    i32.const 0
    i32.gt_s
    if
      i32.const 0
      i32.const 256
      local.get $name_len
      call $log
      drop
    end
    ;; 参数 → 320..384；有参数则回复参数原文，否则回复 `ok`。
    local.get 1
    i32.const 0
    i32.const 320
    i32.const 64
    call $handle_read
    local.set $args_len
    local.get $args_len
    i32.const 0
    i32.gt_s
    if
      i32.const 320
      local.get $args_len
      call $reply
      drop
    else
      i32.const 180
      i32.const 2
      call $reply
      drop
    end
    i32.const 0))
