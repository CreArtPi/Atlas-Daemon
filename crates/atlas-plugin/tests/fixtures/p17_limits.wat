;; P17 夹具：命令插件（`!!ping` → `pong`），用于验证 manifest 配额（FR-PLG-15）。
;; 所需 manifest 权限：command.register。
(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "ping")
  (data (i32.const 12) "ping")
  (data (i32.const 32) "pong")

  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 4
    i32.const 12
    i32.const 4
    i32.const 0
    call $register
    drop
    i32.const 0)

  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 32
    i32.const 4
    call $reply
    drop
    i32.const 0))
