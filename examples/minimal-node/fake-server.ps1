# Atlas 示例用「最小服务端」：模拟 Minecraft 服务端控制台行为（仅用于演示/联调，不是真实服务端）。
# 约定：
#   - 启动后打印一行 vanilla 风格日志（Done 行 → 触发 mcdr.server_startup）；
#   - 读取 stdin：`stop` → 打印 Stopping server 并退出；`println <文本>` → 回显该文本（模拟游戏内聊天/日志）；
#   - 其他行 → 回显 `echo <行>`（模拟服务端收到命令）。
Write-Output '[12:00:00] [Server thread/INFO]: Done (0.10s)! For help, type "help"'
while ($true) {
    $line = [Console]::In.ReadLine()
    if ($line -eq $null) { break }
    if ($line -eq 'stop') { Write-Output '[12:00:00] [Server thread/INFO]: Stopping server'; exit 0 }
    if ($line.StartsWith('println ')) { Write-Output ('[12:00:00] [Server thread/INFO]: ' + $line.Substring(8)); continue }
    Write-Output ('[12:00:00] [Server thread/INFO]: echo ' + $line)
}
