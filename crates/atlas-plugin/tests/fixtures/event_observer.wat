;; 事件观察夹具：收到事件时写日志 `observer-event`（用于验证被前一个插件取消后不再收到）。
;; 所需 manifest 权限：event.listen。
(module
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "observer-event")
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0
    i32.const 0
    i32.const 14
    call $log
    drop
    i32.const 0))
