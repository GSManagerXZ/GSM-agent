# GSM-agent

GSManager 4.0 的节点守护进程，以 Rust + Rutis 承载可独立安装、卸载、升级和热重载的业务插件。现有原生 PTY 会话由独立 Runner 持有，Agent 或插件恢复后可接回原会话。Windows/Linux x86_64 候选包已验收，尚未公开发布。

安装时，把本平台的离线压缩包和安装入口放在同一目录，**无需先解压**。Windows 双击 `gsm-setup.exe`，Linux 执行 `bash gsm-setup.sh`。首装、单插件更新、调试客户端、原生终端和异步任务都见[统一使用文档](docs/usage.md)。

历史证据可查 [R1 实测](docs/verification/r1.md)、[离线安装实测](docs/verification/installation.md)和 [0.3.0 异步任务验收缺口](docs/verification/async-tasks.md)。这些记录不是其它开发入口。

**开发模型只从 [GSM-agent 开发文档](docs/development.md) 接手。** 该文件给出当前任务和验收步骤，并链接本仓的开发规则、通信契约和界面约束。换轮时仍使用同一文件。

独立开发时在本仓提交；需要交付时先推送组件提交，再更新 [GSManager4 主仓](https://github.com/GSManagerXZ/GSManager4) 锁定的版本。
