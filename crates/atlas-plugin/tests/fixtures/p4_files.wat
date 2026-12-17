;; P4 夹具：沙箱文件 API（file_write/file_read/file_list/file_delete）。
;; 注册 `!!files`（level 0）：写 notes/a.txt → 读回 → 列 notes → 删除 → 列根目录（含预置 pre.txt）。
;; 所需 manifest 权限：command.register, files.read, files.write。
(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "file_write" (func $file_write (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "file_read" (func $file_read (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "file_list" (func $file_list (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "file_delete" (func $file_delete (param i32 i32) (result i32)))
  (memory (export "memory") 2)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "files")
  (data (i32.const 12) "files demo")
  (data (i32.const 40) "notes/a.txt")
  (data (i32.const 56) "hello file")
  (data (i32.const 80) "notes")
  (data (i32.const 96) "write-ok")
  (data (i32.const 112) "write-fail")
  (data (i32.const 128) "read-fail")
  (data (i32.const 144) "list-fail")
  (data (i32.const 160) "deleted")
  (data (i32.const 176) "delete-fail")

  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 5
    i32.const 12
    i32.const 10
    i32.const 0
    call $register
    drop
    ;; cmd/run 加载时也写一次 notes/a.txt（便于 `plugin reloadall` 验证落盘）。
    i32.const 40
    i32.const 11
    i32.const 56
    i32.const 10
    call $file_write
    drop
    i32.const 0)

  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    (local $len i32)
    ;; 写
    i32.const 40
    i32.const 11
    i32.const 56
    i32.const 10
    call $file_write
    i32.const 0
    i32.eq
    if
      i32.const 96
      i32.const 8
      call $reply
      drop
    else
      i32.const 112
      i32.const 10
      call $reply
      drop
    end
    ;; 读
    i32.const 40
    i32.const 11
    i32.const 512
    i32.const 256
    call $file_read
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 512
      local.get $len
      call $reply
      drop
    else
      i32.const 128
      i32.const 9
      call $reply
      drop
    end
    ;; 列 notes
    i32.const 80
    i32.const 5
    i32.const 800
    i32.const 256
    call $file_list
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 800
      local.get $len
      call $reply
      drop
    else
      i32.const 144
      i32.const 9
      call $reply
      drop
    end
    ;; 删
    i32.const 40
    i32.const 11
    call $file_delete
    i32.const 0
    i32.eq
    if
      i32.const 160
      i32.const 7
      call $reply
      drop
    else
      i32.const 176
      i32.const 11
      call $reply
      drop
    end
    ;; 列根目录（空路径）
    i32.const 0
    i32.const 0
    i32.const 1024
    i32.const 256
    call $file_list
    local.set $len
    local.get $len
    i32.const 0
    i32.gt_s
    if
      i32.const 1024
      local.get $len
      call $reply
      drop
    end
    i32.const 0))
