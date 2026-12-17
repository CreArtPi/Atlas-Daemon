;; P1 夹具：周期定时任务（`schedule_every`）与取消。
;; 注册 `!!stop`（level 0）；`atlas_on_load` 安排每 10ms 触发一次的任务（任务 ID 1）；
;; `atlas_on_timer` 写日志 `tick`；`atlas_on_command` 取消任务 1 并回复 `stopped`。
;; 所需 manifest 权限：command.register, task.spawn。
(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (import "atlas" "schedule_every" (func $schedule_every (param i64 i32 i32) (result i32)))
  (import "atlas" "cancel" (func $cancel (param i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "stop")
  (data (i32.const 12) "stop timer")
  (data (i32.const 32) "every")
  (data (i32.const 40) "tick")
  (data (i32.const 48) "stopped")

  (func (export "atlas_on_load") (result i32)
    ;; !!stop
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 4
    i32.const 12
    i32.const 10
    i32.const 0
    call $register
    drop
    ;; 每 10ms 触发一次，payload = "every"（任务 ID 1）
    i64.const 10
    i32.const 32
    i32.const 5
    call $schedule_every
    drop
    i32.const 0)

  (func (export "atlas_on_timer") (param i32 i64) (result i32)
    i32.const 0
    i32.const 40
    i32.const 4
    call $log
    drop
    i32.const 0)

  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    i32.const 1
    call $cancel
    drop
    i32.const 48
    i32.const 7
    call $reply
    drop
    i32.const 0))
