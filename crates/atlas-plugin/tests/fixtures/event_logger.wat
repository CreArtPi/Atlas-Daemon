;; 事件日志夹具：记录事件名、载荷文本与事件时间（用于生命周期事件与 mcdr.mcdr_start 验证）。
;; 所需 manifest 权限：event.listen。
(module
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (import "atlas" "event_time_ms" (func $event_time_ms (result i64)))
  (import "atlas" "handle_read" (func $handle_read (param i64 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (data (i32.const 40) "event-time-ok")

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
    call $event_time_ms
    i64.const 0
    i64.gt_s
    if
      i32.const 0
      i32.const 40
      i32.const 13
      call $log
      drop
    end
    i32.const 0))
