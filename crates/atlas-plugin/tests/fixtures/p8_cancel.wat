;; P8 夹具：事件全局取消。
;; `atlas_on_load`：订阅 `mcdr.general_info`；`atlas_on_event`：调用 `atlas.event_cancel()`。
;; 全局取消后，后续插件与后续事件总线监听器（CLI 打印/日志采集等）均不执行。
;; 所需 manifest 权限：event.listen。
(module
  (import "atlas" "subscribe" (func $subscribe (param i32 i32) (result i32)))
  (import "atlas" "event_cancel" (func $event_cancel (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "mcdr.general_info")

  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 17
    call $subscribe
    drop
    i32.const 0)

  (func (export "atlas_on_event") (param i64 i64) (result i32)
    call $event_cancel
    drop
    i32.const 0))
