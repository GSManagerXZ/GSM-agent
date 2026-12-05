# GSM-agent

GSManager 4.0 的节点守护进程。目标是用 Rust + Rutis 承载可独立安装、卸载、升级和热重载的业务插件。未来的游戏进程与终端由独立运行组件持有，不随 Agent 或插件退出。

本仓目前只做初始化，没有可运行的二进制。第一轮开发的是插件宿主、示例插件以及双模式临时客户端；第二轮才从真实产物制作用户安装器。正式面板不在此仓库。

- [开发规则](AGENTS.md)
- [第一轮任务和双平台验收](https://github.com/GSManagerXZ/GSManager4/blob/main/docs/round-01-agent.md)
- [临时客户端规格](https://github.com/GSManagerXZ/GSManager4/blob/main/docs/dev-client.md)
- [统一安装管理规格](https://github.com/GSManagerXZ/GSManager4/blob/main/docs/installer.md)

独立开发时在本仓提交；需要交付时先推送组件提交，再更新 [GSManager4 主仓](https://github.com/GSManagerXZ/GSManager4) 锁定的版本。
