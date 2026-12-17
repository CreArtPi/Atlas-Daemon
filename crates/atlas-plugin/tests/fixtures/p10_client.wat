;; P10 夹具：RPC 调用方插件。
;; 注册 `!!rpc`：调用 calc.echo("ping") 并回复 `queued`；on_event 记录事件名与载荷（前 64 字节）。
;; 所需 manifest 权限：command.register, rpc.call, event.listen。
(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "call_plugin" (func $call (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (import "atlas" "handle_read" (func $handle_read (param i64 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "rpc")
  (data (i32.const 12) "rpc demo")
  (data (i32.const 24) "calc")
  (data (i32.const 32) "echo")
  (data (i32.const 40) "ping")
  (data (i32.const 48) "queued")

  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 3
    i32.const 12
    i32.const 8
    i32.const 0
    call $register
    drop
    i32.const 0)

  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 24
    i32.const 4
    i32.const 32
    i32.const 4
    i32.const 40
    i32.const 4
    call $call
    drop
    i32.const 48
    i32.const 6
    call $reply
    drop
    i32.const 0)

  (func (export "atlas_on_event") (param i64 i64) (result i32)
    (local $len i32)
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
    i32.const 0))
