;; P8 夹具：事件修改（替换载荷为 Text）。
;; `atlas_on_event`：调用 `atlas.event_set_payload("rewritten")`。
;; 所需 manifest 权限：event.listen。
(module
  (import "atlas" "event_set_payload" (func $set_payload (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "rewritten")

  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0
    i32.const 9
    call $set_payload
    drop
    i32.const 0))
