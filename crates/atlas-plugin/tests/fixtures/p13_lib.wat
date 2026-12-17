;; P13 夹具：库插件（仅导出 atlas_on_load + atlas_on_rpc；无事件/命令回调）。
;; on_load 注册 RPC 方法 echo；on_rpc 回复 `lib-v1`。所需权限：rpc.export。
(module
  (import "atlas" "rpc_export" (func $rpc_export (param i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "echo")
  (data (i32.const 8) "lib-v1")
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
