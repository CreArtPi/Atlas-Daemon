;; P15 夹具：读取 CBOR 事件字段（kind / cbor.hex / cbor.byte_length）并写日志。
;; 所需 manifest 权限：event.listen。
(module
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (import "atlas" "event_field" (func $event_field (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "event_time_ms" (func $event_time_ms (result i64)))
  (memory (export "memory") 2)
  (data (i32.const 0) "kind")
  (data (i32.const 8) "cbor.hex")
  (data (i32.const 24) "cbor.byte_length")
  (data (i32.const 48) "event-time-ok")

  (func $log_field (param $field_ptr i32) (param $field_len i32)
    (local $len i32)
    local.get $field_ptr
    local.get $field_len
    i32.const 256
    i32.const 64
    call $event_field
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
    end)

  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0
    i32.const 4
    call $log_field
    i32.const 8
    i32.const 8
    call $log_field
    i32.const 24
    i32.const 16
    call $log_field
    call $event_time_ms
    i64.const 0
    i64.gt_s
    if
      i32.const 0
      i32.const 48
      i32.const 13
      call $log
      drop
    end
    i32.const 0))
