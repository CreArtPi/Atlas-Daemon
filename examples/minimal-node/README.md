# 最小可运行示例：`examples/minimal-node`

按 [`docs/USAGE.md`](../../docs/USAGE.md) 的「快速开始」走一遍新用户路径：**初始化工作目录 → 配置假服务端 → 校验/加载示例插件 → `run` → 控制台与游戏内命令 → 权限 → 打包/签名 → 优雅退出**。

不需要安装 Minecraft、Java 或 Python 第三方库：本目录自带一个「假服务端」脚本（模拟 vanilla 控制台输出/`stop`/`tell` 回显）和一个 WAT 编写的最小插件。

## 目录内容

| 文件 | 用途 |
|-|-|
| `fake-server.ps1` / `fake-server.sh` | 示例用「最小服务端」：启动打印 vanilla `Done (...)` 行；读 stdin：`stop` 退出，`println <文本>` 回显一行（模拟游戏内聊天/日志），其他行回显 `echo <行>` |
| `config.windows.yml` / `config.unix.yml` | 示例节点配置（复制为工作目录的 `config.yml`）；`working_directory: server` 使服务端以 `<workdir>/server` 为 cwd 启动（`fake-server.*` 需放入 `server/`） |
| `plugins/demo/manifest.yml` | 示例插件清单（权限：`event.listen`、`command.register`、`config.read`、`config.write`） |
| `plugins/demo/plugin.wat` | 示例插件源码（WAT，可直接阅读；演示配置读写、命令注册/回复、事件日志） |
| `plugins/demo/plugin.wasm` | 由 `plugin.wat` 编译出的 WASM（579 字节；已提交，无需自己编译） |
| `walkthrough.py` | 自动验证脚本：按下面手动流程逐项执行并校验（Python 3 标准库，Windows/Linux/macOS） |

## 方式 A：自动走一遍（推荐）

在仓库根目录：

```powershell
cargo build -p atlas-cli
python examples/minimal-node/walkthrough.py
```

脚本会：`init` 到 `target/examples-tmp/minimal-node` → 复制示例配置/服务端/插件 → `plugin validate` → `run` 并发送控制台命令与模拟游戏内聊天 → `plugin pack`/`validate` → `cmd` 跨进程权限检查 → 第二次 `run` 用中断信号优雅退出；逐项打印 `ok`/`FAIL`，最后输出 `WALKTHROUGH OK`。

可选参数：`--cli <atlas-cli 路径>`、`--workdir <自定义工作目录>`。
（信号场景在无法发送控制台事件的环境会自动跳过并提示，可手动按 Ctrl-C 验证。）

## 方式 B：手动走一遍

> 命令以 Windows PowerShell 为例；Linux/macOS 把 `atlas-cli` 换成 `target/debug/atlas-cli`，配置用 `config.unix.yml`，服务端脚本用 `fake-server.sh`。
> 假设仓库根目录为当前目录；示例工作目录用 `D:\atlas-demo`（可换成任意路径）。

```powershell
# 1) 初始化（生成 config.yml / permission.yml / plugins/ / config/ / logs/ / .atlas/ 与 server/）
target\debug\atlas-cli.exe init --dir D:\atlas-demo

# 2) 放入示例配置、假服务端与示例插件
Copy-Item examples\minimal-node\config.windows.yml D:\atlas-demo\config.yml
Copy-Item examples\minimal-node\fake-server.ps1 D:\atlas-demo\server\fake-server.ps1
Copy-Item examples\minimal-node\plugins\demo D:\atlas-demo\plugins\demo -Recurse

# 3) 启动前校验插件（manifest/权限/签名）
target\debug\atlas-cli.exe --developer-mode plugin validate D:\atlas-demo\plugins\demo
#   → valid: ... (id=demo, version=1.0.0, ...) / permissions: event.listen, command.register, config.read, config.write
#   → signature: unsigned [policy=warn]（未签名告警但仍加载；签名见「可选：打包与签名」）

# 4) 启动节点（会自动启动假服务端并加载插件；在任意 cwd 执行均可，working_directory=server 解析为 <workdir>/server）
target\debug\atlas-cli.exe run --dir D:\atlas-demo
```

启动后控制台会出现类似（节选）：

```text
[MCDR] 已加载插件 `demo` (1.0.0)
[MCDR] 警告：插件 `demo` 未签名（策略 warn，仍加载）
[MCDR] 插件同步完成：加载 1 / 重载 0 / 卸载 0 / 未变化 0 / 失败 0
[event] mcdr.server_start
[MCDR] 服务端已启动（pid 12345）
[plugin:demo] hello from config
[plugin:demo] event-ok
[event] mcdr.general_info | Done (0.10s)! For help, type "help"
```

在**同一个控制台**里依次输入（每条回车）：

| 输入 | 预期 |
|-|-|
| `!!atlas status` | 版本、handler、启动命令、`default_level=user`、`已加载插件：1`、owner 路径信息 |
| `!!ping hello` | `[MCDR] pong from atlas example`（控制台=owner，满足 `!!ping` 的 `guest(0)` 要求）；同时 `[plugin:demo] cmd-ok` |
| `!!atlas ping` | 不执行插件 `!!ping`：`[MCDR] 未知子命令或参数：ping（输入 `!!atlas` 查看帮助）` |
| `!!help` | 列出插件命令的完整触发词：`!!adm：admin only（需要 admin (3)；插件 \`demo\`）`、`!!ping：reply pong（需要 guest (0)；插件 \`demo\`）` |
| `println <Alice> !!ping from-game` | 假服务端回显 `<Alice> !!ping from-game` → 节点按玩家 Alice（默认 `user`）执行，`tell Alice [MCDR] pong from atlas example`；控制台可见 `[event] mcdr.general_info | echo tell Alice [MCDR] pong from atlas example` |
| `println <Bob> !!adm` | Bob 为 `user(1)`，`!!adm` 需要 `admin(3)` → `[MCDR] 权限不足：命令 \`!!adm\` 需要 admin (3) 权限`，不执行插件回调（`tell` 回给 Bob 原文） |
| `!!atlas permission set Alice admin` | `[MCDR] 已设置 Alice 的权限等级为 admin (3)，并写入 ...\permission.yml` |
| `println <Alice> !!adm` | Alice 已升为 `admin(3)` → `[MCDR] pong from atlas example`（`tell Alice ...`） |
| `!!atlas server stop_exit` | 停止假服务端并退出节点：`[MCDR] 服务端已停止：exit code: 0` → `[atlas-cli] exit code: 0` |

也可以按 `Ctrl-C`（Linux/macOS 为 SIGINT）验证优雅退出：`[MCDR] 收到中断信号（#1）...` → `服务端已停止` → `exit code: 0`。

退出后：

```powershell
# 5) 跨进程查询权限（permission.yml 已落盘）
target\debug\atlas-cli.exe cmd --dir D:\atlas-demo "!!atlas permission query Alice"
#   → [MCDR] Alice 的权限等级为 admin (3)

# 6) 非管理员命令被拒（退出码 1）
target\debug\atlas-cli.exe cmd --dir D:\atlas-demo --as-player Bob "!!atlas status"
#   → [MCDR] 权限不足：需要 admin (3) 权限；进程退出码 1

# 7) 查看示例配置与插件数据目录
Get-Content D:\atlas-demo\config\demo\config.yml     # → greeting: hello from config
```

> `config/demo/config.yml` 由示例插件在首次加载时写入默认 `greeting`（`config_get`/`config_set`）；再次加载时读回已有值。可手工改成别的文本，重载插件（`!!atlas plugin reload demo`）后日志会打印新值。

## 可选：打包与签名

```powershell
# 打包为单文件 .atlas（开发目录与 .atlas 走同一套 manifest/权限校验）
target\debug\atlas-cli.exe --developer-mode plugin pack D:\atlas-demo\plugins\demo --output D:\atlas-demo\demo.atlas
target\debug\atlas-cli.exe --developer-mode plugin validate D:\atlas-demo\demo.atlas

# 生成本地演示签名密钥（仅示例！格式：atlas-node-key-v1 + 64 位十六进制种子；生产请用独立密钥并妥善保管）
python -c "import secrets; open(r'D:\atlas-demo\demo.key','w',encoding='utf-8').write('# Atlas example signing key (demo only)\natlas-node-key-v1\n'+secrets.token_hex(32)+'\n')"

# 签名（输出 signed:/public_key:/trust entry:）
target\debug\atlas-cli.exe --developer-mode plugin sign D:\atlas-demo\demo.atlas --key D:\atlas-demo\demo.key --output D:\atlas-demo\demo.signed.atlas

# 把输出中的 `trust entry: trusted <hex>` 一行原样写入信任根文件（每行一条 trusted/revoked）
# 然后用 enforce 策略校验：
target\debug\atlas-cli.exe --developer-mode plugin validate D:\atlas-demo\demo.signed.atlas --trust D:\atlas-demo\trust.txt --policy enforce
#   → signature: trusted (...) [policy=enforce]；exit 0
```

`run`/`cmd` 上同样可加 `--signature-policy off|warn|enforce --trust FILE`（默认 `warn`；`enforce` 下未签名或不受信任的插件拒绝加载）。详见 `docs/USAGE.md` §5.5。

## 换成真实 Minecraft 服务端

1. 把 Minecraft 服务端文件（`server.jar`、`eula.txt`、`world/` 等）放入 `<workdir>/server/`；编辑 `config.yml`：`handler: vanilla`（当前原型仅 vanilla 风格日志解析）；`server_start_command` 改成真实启动命令（如 `java -Xmx2G -jar server.jar nogui`，在 `server/` 下执行，不要写 `server/server.jar`）；`server_stop_command: stop`；`working_directory` 指向服务端目录（相对节点工作目录或绝对路径；留空则继承节点进程当前目录）。
2. 插件放到 `plugins/`（`.atlas` 或开发目录）。
3. 真实服务端需支持 `tell <player> ...`（游戏内命令回复原型使用 `tell`，不是 MCDR 的 `tellraw`）与 vanilla 日志格式（`<player> message`、`Done (...)` 等）。

## 说明与限制

- 假服务端只模拟控制台行为，不是真实 Minecraft；`println` 仅用于演示游戏内聊天/日志。
- 内置命令根为 `!!atlas`（旧根 `!!MCDR` 已停用）；示例插件用旧 ABI（默认前缀 `!!`）注册 `ping`/`adm`，完整触发词为 `!!ping`/`!!adm`；插件命令**不**挂在 `!!atlas` 下（`!!atlas ping` 只按内置未知子命令处理）。插件 ABI、配置路径、权限键等 Atlas 自有面均为 `atlas` 命名（见 `docs/USAGE.md` 与 README「命名约定」）。
- 示例插件源码 `plugins/demo/plugin.wat` 可修改后用仓库自带的 WAT 编译器重新生成：

  ```powershell
  cargo run -p atlas-plugin --example wat2wasm -- examples/minimal-node/plugins/demo/plugin.wat examples/minimal-node/plugins/demo/plugin.wasm
  ```

- 当前原型的已知限制（Python 插件、模块下发、日志上报等）见 [`docs/USAGE.md` §9](../../docs/USAGE.md)。
