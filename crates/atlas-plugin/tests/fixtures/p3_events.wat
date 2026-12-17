;; P3 夹具：自定义事件注册与派发。
;; `atlas_on_load`：注册自定义事件 `demo:hello` 与命令 `!!go`（level 0）。
;; `atlas_on_command`：`atlas.emit_event("demo:hello", "hi")` 并回复 `emitted`。
;; `atlas_on_event`：返回 0（由观察者插件记录事件）。
;; 所需 manifest 权限：command.register, event.listen。
(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "register_event" (func $register_event (param i32 i32) (result i32)))
  (import "atlas" "emit_event" (func $emit_event (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "go")
  (data (i32.const 12) "emit demo event")
  (data (i32.const 40) "demo:hello")
  (data (i32.const 56) "hi")
  (data (i32.const 64) "emitted")

  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 2
    i32.const 12
    i32.const 15
    i32.const 0
    call $register
    drop
    i32.const 40
    i32.const 10
    call $register_event
    drop
    i32.const 0)

  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 40
    i32.const 10
    i32.const 56
    i32.const 2
    call $emit_event
    drop
    i32.const 64
    i32.const 7
    call $reply
    drop
    i32.const 0)

  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0))
