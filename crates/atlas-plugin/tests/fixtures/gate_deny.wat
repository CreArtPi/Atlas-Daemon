;; 阻塞型事件裁决夹具：始终拒绝（返回 1）并写日志 `gate-denied`。
;; 所需 manifest 权限：gate.decide。
(module
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "gate-denied")
  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 0)
  (func (export "atlas_on_gate") (param i64 i64) (result i32)
    i32.const 0
    i32.const 0
    i32.const 11
    call $log
    drop
    i32.const 1))
