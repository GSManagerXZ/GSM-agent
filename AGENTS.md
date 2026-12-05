# GSM-agent 开发入口

以 [GSManager4 项目规则](https://github.com/GSManagerXZ/GSManager4/blob/main/AGENTS.md) 为准。在主仓子模块中开发时先读本次检出的主仓根规则和对应任务文档；独立检出时从上述链接进入。规则与具体任务有矛盾时先说明，不私自扩展任务。

- Agent 验证节点连接、执行请求；不得增加命令、IP、目录白名单或逐目录授权。系统拒绝要如实反馈。
- 业务能力一律优先纯插件；不能纯插件时，按主仓模板先写清原因、弊端和最小内核变更，待确认。
- 开工先读[首轮任务书](https://github.com/GSManagerXZ/GSManager4/blob/main/docs/round-01-agent.md)。进程、终端、文件和 Docker 目前是后续项，不纳入首轮。
- 交付在本机隔离 Windows 环境和 Linux 测试机 `192.168.10.66` 的 `/root/Code/GSManager4` 独立子目录做实际验证，记录结果并清理。不要将测试目录变成产品限制。
