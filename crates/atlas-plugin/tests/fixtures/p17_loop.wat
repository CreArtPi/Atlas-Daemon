;; P17 夹具：事件回调中的死循环，用于验证 fuel 配额 trap 并记录。
;; 所需 manifest 权限：event.listen。
(module
  (memory (export "memory") 1)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    (loop $forever
      br $forever)
    i32.const 0))
