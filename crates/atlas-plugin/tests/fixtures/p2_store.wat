;; P2 夹具：插件私有 KV 存储（store_get_json/store_set_json/store_delete/store_keys）。
;; 注册 `!!show`（level 0，回复 obj JSON、s JSON、keys JSON）与 `!!del`（level 0，删除 obj 并回复 deleted）。
;; `atlas_on_load`：若 `obj` 不存在则写入 `obj={"a":[1,2]}` 与 `s="hi"`（仅在数据缺失时补齐）。
;; 所需 manifest 权限：command.register, storage.read, storage.write。
(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "handle_len" (func $handle_len (param i64) (result i32)))
  (import "atlas" "store_get_json" (func $store_get_json (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "store_set_json" (func $store_set_json (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "store_delete" (func $store_delete (param i32 i32) (result i32)))
  (import "atlas" "store_keys" (func $store_keys (param i32 i32) (result i32)))
  (memory (export "memory") 2)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "show")
  (data (i32.const 12) "show store")
  (data (i32.const 24) "del")
  (data (i32.const 32) "del store")
  (data (i32.const 40) "obj")
  (data (i32.const 48) "{\"a\":[1,2]}")
  (data (i32.const 64) "s")
  (data (i32.const 68) "\"hi\"")
  (data (i32.const 80) "missing")
  (data (i32.const 92) "deleted")
  (data (i32.const 104) "store missing")

  (func (export "atlas_on_load") (result i32)
    (local $len i32)
    ;; 注册 !!show
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 4
    i32.const 12
    i32.const 10
    i32.const 0
    call $register
    drop
    ;; 注册 !!del
    i32.const 0
    i32.const 2
    i32.const 24
    i32.const 3
    i32.const 32
    i32.const 9
    i32.const 0
    call $register
    drop
    ;; 若 obj 缺失（get < 0）则补齐 obj/s。
    i32.const 40
    i32.const 3
    i32.const 512
    i32.const 256
    call $store_get_json
    local.set $len
    local.get $len
    i32.const 0
    i32.lt_s
    if
      i32.const 40
      i32.const 3
      i32.const 48
      i32.const 11
      call $store_set_json
      drop
      i32.const 64
      i32.const 1
      i32.const 68
      i32.const 4
      call $store_set_json
      drop
    end
    i32.const 0)

  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    (local $len i32)
    ;; `!!del`（长度 5）→ 删除 obj
    i64.const 0
    call $handle_len
    i32.const 5
    i32.eq
    if
      i32.const 40
      i32.const 3
      call $store_delete
      i32.const 0
      i32.eq
      if
        i32.const 92
        i32.const 7
        call $reply
        drop
      else
        i32.const 104
        i32.const 13
        call $reply
        drop
      end
      i32.const 0
      return
    end
    ;; `!!show`：obj / s / keys
    i32.const 40
    i32.const 3
    i32.const 512
    i32.const 256
    call $store_get_json
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 512
      local.get $len
      call $reply
      drop
    else
      i32.const 80
      i32.const 7
      call $reply
      drop
    end
    i32.const 64
    i32.const 1
    i32.const 600
    i32.const 256
    call $store_get_json
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 600
      local.get $len
      call $reply
      drop
    end
    i32.const 800
    i32.const 256
    call $store_keys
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
    i32.const 0))
