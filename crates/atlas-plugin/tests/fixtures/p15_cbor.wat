;; P15 夹具：CBOR 结构化自定义事件。
;; `atlas_on_load`：注册 `!!cbor` 与自定义事件 `demo:cbor`。
;; `atlas_on_command`：cbor_from_json("{\"a\":1}") → emit_event_cbor("demo:cbor", bytes) → reply `cbor-ok`。
;; 所需 manifest 权限：command.register, event.listen。
(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "register_event" (func $register_event (param i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "cbor_from_json" (func $cbor_from_json (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "emit_event_cbor" (func $emit_event_cbor (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "cbor")
  (data (i32.const 12) "cbor demo")
  (data (i32.const 40) "demo:cbor")
  (data (i32.const 56) "{\"a\":1}")
  (data (i32.const 128) "cbor-ok")
  (data (i32.const 140) "encode-fail")
  (data (i32.const 160) "emit-fail")

  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 4
    i32.const 12
    i32.const 9
    i32.const 0
    call $register
    drop
    i32.const 40
    i32.const 9
    call $register_event
    drop
    i32.const 0)

  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    (local $len i32)
    i32.const 56
    i32.const 7
    i32.const 256
    i32.const 64
    call $cbor_from_json
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 40
      i32.const 9
      i32.const 256
      local.get $len
      call $emit_event_cbor
      i32.const 0
      i32.eq
      if
        i32.const 128
        i32.const 7
        call $reply
        drop
      else
        i32.const 160
        i32.const 9
        call $reply
        drop
      end
    else
      i32.const 140
      i32.const 11
      call $reply
      drop
    end
    i32.const 0))
