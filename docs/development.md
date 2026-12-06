# GSM-agent 开发文档（唯一任务入口）

**R3b 进程管理已完成本轮开发与双平台主流程验收。** 交付普通原生进程、原生 PTY 和 Linux Docker 实例；Linux Agent 异常退出后的 Worker 退役已使用正式离线包复测。发行候选未公开发布。具体构建、证据及验证边界见统一使用文档。

- [统一使用文档](usage.md) · [进程实例操作](usage.md#instances) · [双平台验证与边界](usage.md#process-verification)
- [旧版独立 PTY 连续性](usage.md#pty-handoff) · [插件配置与手动重载](usage.md#plugin-configuration)
- [交付约束](constraints/delivery.md) · [节点协议](constraints/node-protocol.md) · [安装管理](constraints/installer.md) · [调试客户端](constraints/dev-client.md)

**安装器“更新运行环境”已完成 Windows、Linux x86_64 实测。** 操作与授权边界见[运行环境说明](usage.md#engine-access)，验收见[更新运行环境验收](usage.md#verification)。候选未公开发布。

下一轮按路线图进入文件管理，待负责人在本页指定任务。
