;; 最小监听者：任何事件返回 0（用于生命周期事件测试中的第二个插件）。
;; 所需 manifest 权限：event.listen。
(module
  (memory (export "memory") 1)
  (func (export "atlas_on_event") (param i64 i64) (result i32)
    i32.const 0))
