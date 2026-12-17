;; P5 夹具：玩家信息（player_info）。
;; 注册 `!!who`（level 0，回复 Alice 的 player_info JSON）与 `!!ghost`（level 0，回复 Ghost 的 player_info JSON）。
;; 所需 manifest 权限：command.register。
(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "handle_len" (func $handle_len (param i64) (result i32)))
  (import "atlas" "player_info" (func $player_info (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "who")
  (data (i32.const 12) "who player info")
  (data (i32.const 32) "ghost")
  (data (i32.const 44) "ghost player info")
  (data (i32.const 64) "Alice")
  (data (i32.const 72) "Ghost")
  (data (i32.const 80) "err")
  (data (i32.const 128) "!!")

  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 3
    i32.const 12
    i32.const 15
    i32.const 0
    call $register
    drop
    i32.const 0
    i32.const 2
    i32.const 32
    i32.const 5
    i32.const 44
    i32.const 17
    i32.const 0
    call $register
    drop
    i32.const 0)

  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    (local $len i32)
    i64.const 0
    call $handle_len
    i32.const 7
    i32.eq
    if
      ;; 用户输入 !!ghost
      i32.const 72
      i32.const 5
      i32.const 256
      i32.const 512
      call $player_info
      local.set $len
    else
      i32.const 64
      i32.const 5
      i32.const 256
      i32.const 512
      call $player_info
      local.set $len
    end
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 256
      local.get $len
      call $reply
      drop
    else
      i32.const 80
      i32.const 3
      call $reply
      drop
    end
    i32.const 0))
