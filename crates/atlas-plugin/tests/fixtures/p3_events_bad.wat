;; P3 负向夹具：内置/保留事件名注册被拒 + 未注册事件派发被拒。
;; `atlas_on_load`：register_event("mcdr.general_info")、register_event("atlas.foo")、emit_event("demo:missing","x")。
;; 所需 manifest 权限：event.listen（缺权限变体用 `[]` 验证 permission 违规）。
(module
  (import "atlas" "register_event" (func $register_event (param i32 i32) (result i32)))
  (import "atlas" "emit_event" (func $emit_event (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "mcdr.general_info")
  (data (i32.const 24) "atlas.foo")
  (data (i32.const 40) "demo:missing")
  (data (i32.const 60) "x")

  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 17
    call $register_event
    drop
    i32.const 24
    i32.const 9
    call $register_event
    drop
    i32.const 40
    i32.const 12
    i32.const 60
    i32.const 1
    call $emit_event
    drop
    i32.const 0)

  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0))
