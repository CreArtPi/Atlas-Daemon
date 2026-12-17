;; P4 负向夹具：沙箱路径校验（`..`、绝对路径、空文件路径）与目录删除拒绝。
;; 注册 `!!bad`（level 0）：各非法调用应返回 `-2`，以 reply 标记。
;; 所需 manifest 权限：command.register, files.read, files.write。
(module
  (import "atlas" "register_command_with_prefix"
    (func $register (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "atlas" "reply" (func $reply (param i32 i32) (result i32)))
  (import "atlas" "file_write" (func $file_write (param i32 i32 i32 i32) (result i32)))
  (import "atlas" "file_delete" (func $file_delete (param i32 i32) (result i32)))
  (import "atlas" "file_list" (func $file_list (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "!!")
  (data (i32.const 4) "bad")
  (data (i32.const 12) "bad paths")
  (data (i32.const 40) "../escape.txt")
  (data (i32.const 60) "a/../../escape.txt")
  (data (i32.const 88) "/abs.txt")
  (data (i32.const 104) "x")
  (data (i32.const 112) "traversal1")
  (data (i32.const 128) "traversal2")
  (data (i32.const 144) "absolute")
  (data (i32.const 160) "list-traversal")
  (data (i32.const 180) "empty-path")

  (func (export "atlas_on_load") (result i32)
    i32.const 0
    i32.const 2
    i32.const 4
    i32.const 3
    i32.const 12
    i32.const 9
    i32.const 0
    call $register
    drop
    i32.const 0)

  (func (export "atlas_on_command") (param i64 i64 i32 i64) (result i32)
    ;; "../escape.txt"
    i32.const 40
    i32.const 13
    i32.const 104
    i32.const 1
    call $file_write
    i32.const -2
    i32.eq
    if
      i32.const 112
      i32.const 10
      call $reply
      drop
    end
    ;; "a/../../escape.txt"
    i32.const 60
    i32.const 19
    i32.const 104
    i32.const 1
    call $file_write
    i32.const -2
    i32.eq
    if
      i32.const 128
      i32.const 10
      call $reply
      drop
    end
    ;; "/abs.txt"
    i32.const 88
    i32.const 8
    i32.const 104
    i32.const 1
    call $file_write
    i32.const -2
    i32.eq
    if
      i32.const 144
      i32.const 8
      call $reply
      drop
    end
    ;; 列 "../" 应 -2
    i32.const 40
    i32.const 3
    i32.const 512
    i32.const 64
    call $file_list
    i32.const -2
    i32.eq
    if
      i32.const 160
      i32.const 14
      call $reply
      drop
    end
    ;; 删除空路径应 -2
    i32.const 0
    i32.const 0
    call $file_delete
    i32.const -2
    i32.eq
    if
      i32.const 180
      i32.const 10
      call $reply
      drop
    end
    i32.const 0))
