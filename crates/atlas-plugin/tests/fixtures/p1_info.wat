;; P1 夹具：节点运行时查询（server_status / online_players）与事件时间（event_time_ms）。
;; 注册 `!!p1`（level 0）：回复 server_status JSON、online_players JSON。
;; `atlas_on_event`：把事件名（句柄 0）与载荷文本（句柄 1）写入日志；event_time_ms > 0 时写 `event-time-ok`。
;; 所需 manifest 权限：command.register, event.listen。
(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (import "atlas" "server_status" (func $server_status (param i32 i32) (result i32)))
  (import "atlas" "online_players" (func $online_players (param i32 i32) (result i32)))
  (import "atlas" "event_time_ms" (func $event_time_ms (result i64)))
  (import "atlas" "handle_read" (func $handle_read (param i64 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "p1")
  (data (i32.const 8) "runtime info")
  (data (i32.const 40) "event-time-ok")

  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 2
    i32.const 8
    i32.const 12
    i32.const 0
    call $register
    drop
    i32.const 0)

  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    (local $len i32)
    ;; server_status JSON → reply
    i32.const 512
    i32.const 256
    call $server_status
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 512
      local.get $len
      call $reply
      drop
    end
    ;; online_players JSON → reply
    i32.const 800
    i32.const 256
    call $online_players
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 800
      local.get $len
      call $reply
      drop
    end
    i32.const 0)

  (func (export "atlas_on_event") (param i64 i64) (result i32)
    (local $len i32)
    ;; event name → 256..320 → log
    i64.const 0
    i32.const 0
    i32.const 256
    i32.const 64
    call $handle_read
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 0
      i32.const 256
      local.get $len
      call $log
      drop
    end
    ;; payload text → 320..384 → log
    i64.const 1
    i32.const 0
    i32.const 320
    i32.const 64
    call $handle_read
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 0
      i32.const 320
      local.get $len
      call $log
      drop
    end
    ;; event_time_ms > 0 → log("event-time-ok")
    call $event_time_ms
    i64.const 0
    i64.gt_s
    if
      i32.const 0
      i32.const 40
      i32.const 13
      call $log
      drop
    end
    i32.const 0))
