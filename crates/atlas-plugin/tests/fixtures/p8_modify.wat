;; P8 夹具：事件修改（Info.message）。
;; `atlas_on_event`：调用 `atlas.event_set_info_message("patched-from-plugin")`（仅 Info 载荷成功）。
;; 所需 manifest 权限：event.listen。
(module
  (import "atlas" "event_set_info_message" (func $set_message (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "patched-from-plugin")

  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0
    i32.const 19
    call $set_message
    drop
    i32.const 0))
