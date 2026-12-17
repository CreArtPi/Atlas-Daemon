;; P0 ABI 夹具：时钟 / 配置 JSON / 权限写入 / server_write / 定时任务 / 动态补全。
;;
;; 注册：`!!ops`（level 0）与 `!!dyn`（level 0）。
;; `atlas_on_load`：写 JSON 配置 `obj={"a":[1,2],"b":"x"}`、安排 0ms 任务（应触发）与 1000ms 任务（随后取消）、
;; 设置 Bob 权限为 admin(3)。
;; `atlas_on_command`：验证 now_ms>0 → 日志 clock-ok；读 `obj` 并 reply JSON；删除 `obj` 并 reply `removed`；
;; 调 `server_write("say hi")`、`permission_set("Bob",3)`；reply `ops-done`。
;; `atlas_on_timer`：日志 `timer-ok`（不读 payload）。
;; `atlas_on_complete`：动态补全候选 `Alice` / `Bob`。
;;
;; 所需 manifest 权限（正常测试）：command.register, config.read, config.write, permission.write,
;; server.write, task.spawn；缺权限测试可只声明 command.register/config.read/config.write。
(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "log" (func $log (param i32 i32 i32) (result i32)))
  (import "atlas" "config_set_json" (func $config_set_json (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "config_get_json" (func $config_get_json (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "config_remove" (func $config_remove (param i32 i32) (result i32)))
  (import "atlas" "now_ms" (func $now_ms (result i64)))
  (import "atlas" "schedule" (func $schedule (param i64 i32 i32) (result i32)))
  (import "atlas" "cancel" (func $cancel (param i32) (result i32)))
  (import "atlas" "server_write" (func $server_write (param i32 i32) (result i32)))
  (import "atlas" "permission_set" (func $permission_set (param i32 i32 i32) (result i32)))
  (memory (export "memory") 2)

  (data (i32.const 0) "!!")
  (data (i32.const 4) "ops")
  (data (i32.const 8) "p0 ops")
  (data (i32.const 16) "dyn")
  (data (i32.const 20) "dynamic complete")
  (data (i32.const 40) "say hi")
  (data (i32.const 48) "Bob")
  (data (i32.const 56) "tick")
  (data (i32.const 64) "obj")
  ;; {"a":[1,2],"b":"x"}（19 字节）
  (data (i32.const 70) "{\"a\":[1,2],\"b\":\"x\"}")
  (data (i32.const 96) "removed")
  (data (i32.const 110) "clock-ok")
  (data (i32.const 124) "timer-ok")
  (data (i32.const 140) "Alice")
  (data (i32.const 150) "never")
  (data (i32.const 160) "ops-done")

  (func (export "atlas_on_load") (result i32)
    ;; !!ops
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 3
    i32.const 8
    i32.const 6
    i32.const 0
    call $register
    drop
    ;; !!dyn
    i32.const 0
    i32.const 2
    i32.const 16
    i32.const 3
    i32.const 20
    i32.const 16
    i32.const 0
    call $register
    drop
    ;; config_set_json("obj", {"a":[1,2],"b":"x"})
    i32.const 64
    i32.const 3
    i32.const 70
    i32.const 19
    call $config_set_json
    drop
    ;; 任务 1：0ms 后触发（应触发）；任务 2：1000ms 后触发（随后取消）。
    i64.const 0
    i32.const 56
    i32.const 4
    call $schedule
    drop
    i64.const 1000
    i32.const 150
    i32.const 5
    call $schedule
    drop
    ;; 取消任务 2（`atlas.schedule` 按调用顺序返回 1、2）。
    i32.const 2
    call $cancel
    drop
    ;; permission_set("Bob", 3)
    i32.const 48
    i32.const 3
    i32.const 3
    call $permission_set
    drop
    i32.const 0)

  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    (local $len i32)
    ;; now_ms > 0 → log("clock-ok")
    call $now_ms
    i64.const 0
    i64.gt_s
    if
      i32.const 0
      i32.const 110
      i32.const 8
      call $log
      drop
    end
    ;; config_get_json("obj", buf=512, len=128) → reply JSON
    i32.const 64
    i32.const 3
    i32.const 512
    i32.const 128
    call $config_get_json
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 512
      local.get $len
      call $reply
      drop
    end
    ;; config_remove("obj") == 0 → reply "removed"
    i32.const 64
    i32.const 3
    call $config_remove
    i32.const 0
    i32.eq
    if
      i32.const 96
      i32.const 7
      call $reply
      drop
    end
    ;; server_write("say hi")
    i32.const 40
    i32.const 6
    call $server_write
    drop
    ;; permission_set("Bob", 3)
    i32.const 48
    i32.const 3
    i32.const 3
    call $permission_set
    drop
    ;; reply("ops-done")
    i32.const 160
    i32.const 8
    call $reply
    drop
    i32.const 0)

  (func (export "atlas_on_timer") (param i32 i64) (result i32)
    i32.const 0
    i32.const 124
    i32.const 8
    call $log
    drop
    i32.const 0)

  (func (export "atlas_on_complete") (param i64 i64) (result i32)
    i32.const 140
    i32.const 5
    call $reply
    drop
    i32.const 48
    i32.const 3
    call $reply
    drop
    i32.const 0))
