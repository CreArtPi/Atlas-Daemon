;; 事件取消夹具：`atlas_on_event` 中调用 `atlas.event_cancel()`，阻止后续插件收到该事件。
;; 所需 manifest 权限：event.listen。
(module
  (import "atlas" "event_cancel" (func $event_cancel (result i32)))
  (memory (export "memory") 1)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    call $event_cancel
    drop
    i32.const 0))
