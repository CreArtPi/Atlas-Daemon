#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Atlas 最小示例：按 docs/USAGE.md 走一遍新用户路径（自动验证脚本）。

覆盖：
  init → 复制示例配置/假服务端/示例插件 → `plugin validate` → `run`
  → 控制台命令（status / 插件命令 / !!help）
  → 游戏内聊天命令（<Alice> ping 成功、<Bob> adm 权限不足、`permission set Alice admin` 后 Alice adm 成功）
  → `plugin pack` + 打包后校验
  → `server stop_exit` 优雅退出
  → `cmd` 跨进程查询权限 / 非管理员被拒
  → 第二次 `run` + 中断信号（Ctrl-Break / SIGINT）优雅退出
  → 配置落盘 `config/demo/config.yml`

用法（在仓库根目录）：
    cargo build -p atlas-cli
    python examples/minimal-node/walkthrough.py
可选参数：--cli PATH（指定 atlas-cli 可执行文件）、--workdir PATH（默认 target/examples-tmp/minimal-node）。
仅依赖 Python 3 标准库；Windows 与 Linux/macOS 均可运行（信号场景在无法发送控制台事件的环境会跳过并提示）。
"""
import argparse
import os
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

EXAMPLE_DIR = Path(__file__).resolve().parent
REPO_ROOT = EXAMPLE_DIR.parents[1]
IS_WINDOWS = os.name == "nt"


def decode(data: bytes) -> str:
    return data.decode("utf-8", errors="replace")


def run_cli(cli: Path, args, workdir=None):
    completed = subprocess.run(
        [str(cli)] + [str(arg) for arg in args],
        cwd=str(workdir) if workdir else str(REPO_ROOT),
        capture_output=True,
    )
    return completed.returncode, decode(completed.stdout), decode(completed.stderr)


def check(condition: bool, label: str, failures: list, detail: str = "") -> None:
    if condition:
        print(f"  ok   {label}")
    else:
        print(f"  FAIL {label}")
        if detail:
            print("       " + detail.replace("\n", "\n       ")[:2000])
        failures.append(label)


def spawn_run(cli: Path, workdir: Path):
    kwargs = {}
    if IS_WINDOWS:
        kwargs["creationflags"] = subprocess.CREATE_NEW_PROCESS_GROUP
    return subprocess.Popen(
        [str(cli), "run", "--dir", str(workdir)],
        cwd=str(REPO_ROOT),
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        **kwargs,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description="Atlas minimal-node walkthrough")
    parser.add_argument("--cli", default=None, help="atlas-cli 可执行文件路径")
    parser.add_argument("--workdir", default=None, help="工作目录（默认 target/examples-tmp/minimal-node）")
    args = parser.parse_args()

    cli = (
        Path(args.cli)
        if args.cli
        else REPO_ROOT / "target" / "debug" / ("atlas-cli.exe" if IS_WINDOWS else "atlas-cli")
    )
    if not cli.exists():
        print(f"找不到 {cli}；请先在仓库根目录执行：cargo build -p atlas-cli")
        return 2
    workdir = Path(args.workdir) if args.workdir else REPO_ROOT / "target" / "examples-tmp" / "minimal-node"
    if workdir.exists():
        shutil.rmtree(workdir)
    workdir.mkdir(parents=True)
    failures: list = []

    print("== 1. 初始化工作目录与复制示例文件 ==")
    code, out, err = run_cli(cli, ["init", "--dir", workdir])
    check(code == 0 and (workdir / "config.yml").exists(), "atlas-cli init", failures, out + err)
    # 新布局：初始化创建 server/；默认 config.yml 的 working_directory 为 server，并给出启动命令示例。
    check((workdir / "server").is_dir(), "init 创建 server/ 目录", failures, out + err)
    default_cfg = (workdir / "config.yml").read_text(encoding="utf-8")
    check(
        "working_directory: server" in default_cfg
        and "java -Xmx2G -jar server.jar nogui" in default_cfg,
        "init 默认 working_directory: server 与启动命令示例",
        failures,
        default_cfg,
    )
    config_src = EXAMPLE_DIR / ("config.windows.yml" if IS_WINDOWS else "config.unix.yml")
    shutil.copy2(config_src, workdir / "config.yml")
    # Minecraft 服务端文件（示例为假服务端）放入 server/；配置中的启动命令在 server/ 下执行。
    server_src = EXAMPLE_DIR / ("fake-server.ps1" if IS_WINDOWS else "fake-server.sh")
    shutil.copy2(server_src, workdir / "server" / server_src.name)
    shutil.copytree(EXAMPLE_DIR / "plugins", workdir / "plugins", dirs_exist_ok=True)
    print(f"  workdir: {workdir}")

    print("== 2. 校验示例插件 ==")
    code, out, err = run_cli(cli, ["--developer-mode", "plugin", "validate", workdir / "plugins" / "demo"])
    check(code == 0 and "valid" in out, "plugin validate 示例插件", failures, out + err)
    print("  " + out.strip().replace("\n", "\n  "))

    print("== 3. run：启动、命令、插件、游戏内命令、权限 ==")
    proc = spawn_run(cli, workdir)
    time.sleep(2.5)
    proc.stdin.write(
        (
            "!!atlas status\n"
            "!!ping hello\n"
            "!!atlas ping\n"
            "!!help\n"
            "!!MCDR status\n"
            "println <Alice> !!ping from-game\n"
            "println <Bob> !!adm\n"
        ).encode("utf-8")
    )
    proc.stdin.flush()
    time.sleep(1.5)
    proc.stdin.write(
        (
            "!!atlas permission set Alice admin\n"
            "!!atlas permission query Alice\n"
            "println <Alice> !!adm\n"
        ).encode("utf-8")
    )
    proc.stdin.flush()
    time.sleep(1.5)
    proc.stdin.write(b"!!atlas server stop_exit\n")
    proc.stdin.flush()
    out_b, err_b = proc.communicate(timeout=30)
    first_run_out, out, err = decode(out_b), decode(out_b), decode(err_b)
    check(proc.returncode == 0, f"run 退出码 0（实际 {proc.returncode}）", failures, out + err)
    check("[MCDR] 服务端已启动" in out, "服务端已启动", failures, out)
    check("[plugin:demo] hello from config" in out, "插件 on_load 读取配置并输出日志", failures, out)
    check("[plugin:demo] event-ok" in out, "插件收到事件（event-ok 日志）", failures, out)
    check("[MCDR] 已加载插件 `demo`" in out, "插件加载成功", failures, out)
    check("default_level=user" in out and "已加载插件：1" in out, "status 输出（权限/插件计数）", failures, out)
    check("[MCDR] pong from atlas example" in out, "控制台执行插件命令 ping", failures, out)
    check("[plugin:demo] cmd-ok" in out, "插件命令回调日志", failures, out)
    check("echo tell Alice [MCDR] pong from atlas example" in out, "游戏内 Alice ping → tell 回复", failures, out)
    check("echo tell Bob [MCDR]" in out and "admin (3)" in out, "游戏内 Bob adm 被拒（权限不足）", failures, out)
    check(
        "echo tell Bob [MCDR] pong from atlas example" not in out,
        "Bob 被拒时不执行命令回调",
        failures,
        out,
    )
    check(
        "!!ping：reply pong" in out and "!!adm：admin only" in out,
        "!!help 列出插件命令与描述（完整触发词）",
        failures,
        out,
    )
    check("需要 guest (0)" in out and "需要 admin (3)" in out, "!!help 列出所需权限等级", failures, out)
    check(
        "未知子命令或参数：ping" in out,
        "!!atlas ping 不执行插件 !!ping（内置未知子命令）",
        failures,
        out,
    )
    check(
        "[MCDR] 未知命令：!!MCDR status（输入 !!help 查看帮助）" in out,
        "旧根 !!MCDR 不再有效（未知命令提示）",
        failures,
        out,
    )
    check(
        out.count("echo tell Alice [MCDR] pong from atlas example") >= 2,
        "permission set Alice admin 后 Alice adm 成功",
        failures,
        out,
    )
    check("Alice 的权限等级为 admin (3)" in out, "permission query（游戏内命令输出）", failures, out)
    check("服务端已停止" in out and "[atlas-cli] exit code: 0" in out, "server stop_exit 优雅退出", failures, out)
    config_file = workdir / "config" / "demo" / "config.yml"
    config_text = config_file.read_text(encoding="utf-8") if config_file.exists() else ""
    check("greeting" in config_text and "hello from config" in config_text, "配置落盘 config/demo/config.yml", failures, config_text)
    print(f"  plugin logs/config: {config_file}")

    print("== 4. 打包与校验 ==")
    packed = workdir.parent / "minimal-node-demo.atlas"
    code, out, err = run_cli(cli, ["--developer-mode", "plugin", "pack", workdir / "plugins" / "demo", "--output", packed])
    check(code == 0 and packed.exists(), "plugin pack", failures, out + err)
    code, out, err = run_cli(cli, ["--developer-mode", "plugin", "validate", packed])
    check(code == 0 and "valid" in out, "plugin validate 打包产物", failures, out + err)

    print("== 5. cmd：跨进程权限与角色分级 ==")
    code, out, err = run_cli(cli, ["cmd", "--dir", workdir, "!!atlas permission query Alice"])
    check(code == 0 and "Alice 的权限等级为 admin (3)" in out, "cmd permission query Alice（跨进程持久化）", failures, out + err)
    code, out, err = run_cli(cli, ["cmd", "--dir", workdir, "--as-player", "Bob", "!!atlas status"])
    check(code == 1 and "权限不足" in (out + err), "cmd --as-player Bob status 被拒（退出码 1）", failures, out + err)
    code, out, err = run_cli(cli, ["cmd", "--dir", workdir, "--as-player", "Alice", "!!atlas status"])
    check(
        code == 0 and "Atlas-MCDR 版本" in out,
        "cmd --as-player Alice status 允许（admin）",
        failures,
        out + err,
    )

    print("== 6. 第二次 run：中断信号优雅退出 ==")
    proc = spawn_run(cli, workdir)
    time.sleep(2.8)
    signal_sent = True
    try:
        if IS_WINDOWS:
            proc.send_signal(signal.CTRL_BREAK_EVENT)
        else:
            proc.send_signal(signal.SIGINT)
    except (OSError, ValueError) as error:
        signal_sent = False
        print(f"  跳过信号场景（当前环境无法发送控制台事件/信号：{error}）；可手动在控制台按 Ctrl-C 验证")
        proc.kill()
        proc.communicate()
    if signal_sent:
        out_b, err_b = proc.communicate(timeout=30)
        out, err = decode(out_b), decode(err_b)
        check(proc.returncode == 0, f"信号退出码 0（实际 {proc.returncode}）", failures, out + err)
        check("[MCDR] 收到中断信号（#1）" in out, "收到中断信号提示", failures, out + err)
        check("服务端已停止" in out, "信号路径先停止服务端", failures, out + err)
        check("[atlas-cli] exit code: 0" in out, "信号路径退出节点", failures, out + err)

    print()
    if failures:
        print(f"WALKTHROUGH FAILED（{len(failures)} 项）：{', '.join(failures)}")
        print("\n--- 首次 run 输出 ---\n" + first_run_out)
        return 1
    print("WALKTHROUGH OK：新用户路径全部通过。")
    return 0


if __name__ == "__main__":
    sys.exit(main())
