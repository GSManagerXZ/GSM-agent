# GSM-agent

**GSManager 4.0 的节点程序和插件框架。** Agent 安装在实际运行游戏的机器上，接收 [GSM-panel](https://github.com/GSManagerXZ/GSM-panel) 的请求，在本机管理游戏进程、终端、文件和运行环境。它不是 Web 管理面板，也可以配合仓库提供的独立调试客户端使用。

[安装 GSManager](https://github.com/GSManagerXZ/GSManager4#下载安装) · [本地开发](#本地开发) · [开源许可与闭源授权](#开源许可与闭源授权)

## Agent 如何工作？

Agent 用 Rust 编写。核心负责验证连接、发现能力、管理插件和调度持久任务；游戏进程管理、文件管理、部署等业务由插件实现。插件可以独立安装、更新和重载。管理请求走 gRPC，文件内容走 HTTP(S)，长耗时操作提交后返回任务 ID，调用方可以按原任务查询结果。

| 目录或文件 | 内容 |
| --- | --- |
| [`crates/agent/`](crates/agent/) | Agent 宿主、远程接口与任务调度。 |
| [`crates/plugin-sdk/`](crates/plugin-sdk/) | 插件 SDK，用于定义能力、动作、配置和生命周期。 |
| [`plugins/`](plugins/) | 业务插件和示例，可从 [`demo-echo`](plugins/demo-echo/) 开始。 |
| [`proto/`](proto/) | Agent 对外的 Protobuf 协议。 |
| [`tools/`](tools/) | 开发启动器、调试客户端和统一安装工具。 |

## 本地开发

准备 Git、Rust/Cargo（版本见 [Cargo 工作区配置](Cargo.toml)）和对应平台的链接器。构建包含 Go 插件的离线包还需要 Go；只开发 Agent 不需要安装面板的前端工具链。

```sh
git clone https://github.com/GSManagerXZ/GSM-agent.git
cd GSM-agent
```

在本仓根目录运行独立开发入口：

| 平台 | 命令 |
| --- | --- |
| Windows | `pwsh -File .\dev.ps1` |
| Linux | `sh ./dev.sh` |

菜单选 `1` 启动开发 Agent 和调试客户端，选 `2` 可以构建全部、指定插件或仅构建框架。只出包时，在是否应用到开发环境的提示中选择 `N`。开发入口使用工作区内独立的开发状态，不会更新正式安装。

在本仓根目录可用 `cargo check --workspace --locked` 检查 Rust 工作区，或用 `cargo test --workspace --locked` 运行 Rust 测试。开发插件时优先使用 SDK：短操作直接返回，长操作交给 Agent 的持久任务框架，不另起任务队列或直接写任务数据库。

- **开发与贡献：** [开发文档](docs/development.md)、[项目规则](AGENTS.md)和[交付约束](docs/constraints/delivery.md)。
- **协议与调试：** [节点通信约定](docs/constraints/node-protocol.md)和[开发菜单、构建与调试说明](../GSM-Docs/docs-agent/cli-and-diagnostics.mdx)。
- **与面板联调：** 从 [GSManager4 主仓](https://github.com/GSManagerXZ/GSManager4)递归检出两个子模块，使用主仓统一开发入口。只想安装使用，请从主仓获取发布包，不必自行编译 Agent。

## 开源许可与闭源授权

**本仓库采用 GNU 通用公共许可证第 3 版（GPL-3.0）。** 请遵守[许可证全文](LICENSE)，尊重作者的劳动成果和开源社区的规则。

如果您修改了本仓库中受 GPL-3.0 约束的源码并向他人分发修改版，必须按 GPL-3.0 授权整个受该许可证约束的修改版，保留版权与许可声明，并按许可证要求向接收者提供完整的对应源码，包含您的修改，而不是只提供二进制文件。仅在内部修改和使用、未向他人分发时，GPL-3.0 不要求公开这些修改。

**如需闭源开发，请事先联系作者 QQ：3354416548，登记并取得另行授权。** 在取得授权前，请按 GPL-3.0 的条款使用和分发。谢谢。
