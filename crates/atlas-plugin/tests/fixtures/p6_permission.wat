;; P6 夹具：加载时通过 permission_set 修改权限（Alice → helper=2），触发 `atlas.permission_changed`。
;; 所需 manifest 权限：permission.write。
(module
  (import "atlas" "permission_set" (func $permission_set (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "Alice")

  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 5
    i32.const 2
    call $permission_set
    drop
    i32.const 0)

  ;; 宿主要求至少导出 on_event 或 on_command。
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0))
