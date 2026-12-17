;; P13 夹具：库插件热重载后的 v2（回复 `lib-v2`）。
(module
  (import "atlas" "rpc_export" (func $rpc_export (param i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "echo")
  (data (i32.const 8) "lib-v2")
  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 4
    call $rpc_export
    drop
    i32.const 0)
  (func (export "atlas_on_rpc") (param i64 i64) (result i32)
    i32.const 8
    i32.const 6
    call $reply
    drop
    i32.const 0))
