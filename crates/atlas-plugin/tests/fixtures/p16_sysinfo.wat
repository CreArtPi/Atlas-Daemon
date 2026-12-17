;; P16 夹具：系统信息（`atlas.sysinfo` → JSON）。
;; 注册 `!!sysinfo`：调用 sysinfo 并回复 JSON（失败回复 `err`）。
;; 所需 manifest 权限：command.register, system.read。
(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "sysinfo" (func $sysinfo (param i32 i32) (result i32)))
  (memory (export "memory") 8)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "sysinfo")
  (data (i32.const 16) "system info")
  (data (i32.const 48) "err")
  (data (i32.const 64) "!!")

  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 7
    i32.const 16
    i32.const 11
    i32.const 0
    call $register
    drop
    i32.const 0)

  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    (local $len i32)
    i32.const 1024
    i32.const 262144
    call $sysinfo
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 1024
      local.get $len
      call $reply
      drop
    else
      i32.const 48
      i32.const 3
      call $reply
      drop
    end
    i32.const 0))
