;; P10 夹具：RPC 目标插件（导出 `echo` 方法，回显 payload）。
;; `atlas_on_load`：rpc_export("echo")；`atlas_on_rpc`：读取 payload 句柄并 reply（空则 reply `empty`）。
;; 所需 manifest 权限：rpc.export。
(module
  (import "atlas" "rpc_export" (func $rpc_export (param i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "handle_read" (func $handle_read (param i64 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "echo")
  (data (i32.const 8) "empty")

  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 4
    call $rpc_export
    drop
    i32.const 0)

  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0)

  (func (export "atlas_on_rpc") (param i64 i64) (result i32)
    (local $len i32)
    i64.const 1
    i32.const 0
    i32.const 256
    i32.const 1024
    call $handle_read
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 256
      local.get $len
      call $reply
      drop
    else
      i32.const 8
      i32.const 5
      call $reply
      drop
    end
    i32.const 0))
