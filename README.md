# GSM-agent

GSManager 4.0 的节点守护进程。目标是用 Rust + Rutis 承载可独立安装、卸载、升级和热重载的业务插件。未来的游戏进程与终端由独立运行组件持有，不随 Agent 或插件退出。

安装时，把本平台的离线压缩包和安装入口放在同一个目录，**不要先解压**。Windows 双击 `gsm-setup.exe`，Linux 执行 `bash gsm-setup.sh`；首装、单插件更新和调试客户端添加节点见[安装与多节点使用说明](docs/user/installation.md)。两端的实际安装、窗口和节点切换结果见[发行物验收记录](docs/verification/installation.md)。本项目目前没有游戏管理功能或正式面板。

R1 的底层 CLI、插件热更新及网络协议仍可单独使用；参见 [R1 使用说明](docs/user/r1.md)和 [R1 验收记录](docs/verification/r1.md)。

**开发模型只从 [GSM-agent 开发文档](docs/development.md) 接手。** 该文件给出当前任务和验收步骤，并链接本仓的开发规则、通信契约和界面约束。换轮时仍使用同一文件。

独立开发时在本仓提交；需要交付时先推送组件提交，再更新 [GSManager4 主仓](https://github.com/GSManagerXZ/GSManager4) 锁定的版本。
