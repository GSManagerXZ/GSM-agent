# Agent 0.2.0 插件管理验收

2026-12-05，组件基线 `20c06a6` 上的本次变更。两端从同一快照用开发菜单 **2 → 全部 → 不应用** 生成，源码快照 SHA-256 `3769e133a608cdf054b807bfbf006b0f85a6a16dca765ee62c685a9a2b743ec9`。Windows x86_64 使用 Rust 1.94；Linux 为 `192.168.10.66` 指定验证机内的 Ubuntu 24.04/systemd 255 x86_64 独立系统客体，使用 Rust 1.99。节点使用产品的 HTTPS、真实证书指纹与节点令牌，不用测试开关或模拟 Agent。验证后只交付下表四份发行文件；用于负向测试的包不分发。

| 平台与文件 | 字节数 | SHA-256 |
| --- | ---: | --- |
| [Windows 入口](../../dist/plugin-management-0.2.0/windows-x86_64/gsm-setup.exe) | 1,716,224 | `f39c3ed13737df647130454c982073e0143308d8e1209e6aa6ca91d77ba9941b` |
| [Windows 离线包](../../dist/plugin-management-0.2.0/windows-x86_64/gsm-agent-windows-x86_64.zip) | 7,880,537 | `d05419a1b503d0bd80af1d8057c624b4b04333efb3f391cf67fe81da26b78d49` |
| [Linux 入口](../../dist/plugin-management-0.2.0/linux-x86_64/gsm-setup.sh) | 1,085,821 | `1236f712023c9df4d5a3ac15ca3ab5819854c1cb7bf45448c6a1b7a45a4532c6` |
| [Linux 离线包](../../dist/plugin-management-0.2.0/linux-x86_64/gsm-agent-linux-x86_64.tar.gz) | 10,345,369 | `f22f439b9cf8332c2fcddac1e8f12eb6bcd4ae36336b807a31a3e56f2287e8d4` |

## 实际操作与结果

| 用例 | 实际结果 |
| --- | --- |
| 同目录首装 | 在 Windows ConPTY 运行正式 EXE，Linux 在 systemd 客体的真实 PTY 执行正式脚本；按高级菜单选择独立安装根和监听端口，再走首装默认全选。两端鉴权和健康检查通过，两个示例都已装但 `enabled=false`、无 Worker、能力表为空。Windows 为当前普通账户的后台进程；Linux 正式单元为 `active`，使用 `_gsm_agent`。Linux 客体第一次以 Docker 的 `noexec` 临时挂载运行，入口明确拒绝；仅调整客体 `/tmp` 为可执行的正常挂载后用同一产物复验，未改宿主。 |
| 浏览器启用与调用 | 使用各自发行包内的客户端，在真实 Chromium 打开插件列表并点击启用回显。Worker 第 1 代执行 `on_start` 后可调用。Windows 回显请求 `r-93586027-e5d5-4f86-be08-7da4fab22343` 返回 `gsm-pluginlife-windows`；Linux 请求 `r-6d476f18-4194-4f89-b80b-13d2f4cdd2f7` 返回 `gsm-pluginlife-linux`。Linux 高级模式选择 `ListPlugins`，发送 `{}` 得到 `ListPlugins · OK`。 |
| 禁用／卸载和重启 | Windows 在浏览器禁用回显，真实归档出现 `on_stop` 完成，能力撤回；通过正式入口重启后 `bootId` 改变、仍无回显 Worker。Linux 从浏览器卸载正在运行的回显，日志显示 `on_stop` 完成，对应自有版本目录消失；从浏览器重新安装真实同平台包后默认禁用，正式入口重启仍不加载。Windows 另通过安装器“管理插件”启用进程标识，真实显示启用。 |
| 兼容性／目录 | 两端客户端均显示实际异平台发行包但按钮禁用，原因是本包缺当前平台构建。另制作确实要求 Agent `>=9.0.0` 的测试包，两个 UI 均显示当前 `0.2.0`、不可安装。对两个不可选项直接发 `InstallPlugin` 仍拒绝，分别返回 `MISSING_PLATFORM_BUILD` 和 `AGENT_VERSION_MISMATCH`。Windows 安装器选择 Linux 归档也不给出可选组件。Windows 从列表取得真实候选后替换原归档，先前摘要的安装回执 `windows-edge-c9f0e596` 返回 `CANDIDATE_CHANGED`。 |
| 依赖、强停、独立性 | 用保留真实回显 Worker 且增加 `demo.identity` 依赖的测试包在两端进行真实 gRPC 测试。身份插件禁用时启用回显被拒；按顺序启用后，直接禁用或卸载被依赖的身份插件被拒，并返回依赖方 ID。强停拒绝过期 `bootId`，用正确标识强停回显第 3 代只禁用并退出该代，身份 Worker 第 2 代和 Agent 启动标识保持不变。被依赖插件在回显禁用但仍安装时仍不能卸载；先卸载回显后再装正式包成功，示例仍默认禁用。Windows 该轮 boot `d5c612b6-973c-4214-a3f0-296b7e8ca116`；Linux boot `728e42e3-485d-440c-b499-b3f2866c4054`。 |
| 清理失败与恢复 | Windows 用实际文件句柄占用已禁用回显的 Worker 文件，调用卸载得 `windows-edge-cc5f4c09`，明确留在禁用、待卸载，文件没有被伪报删除。释放句柄、用正式入口重启，插件记录仍待卸载且不启动；重试 `windows-edge-88bd1c70` 后记录与文件实际移除。 |
| 鉴权 | Linux 节点用 HTTP/2 连接但不给令牌，插件列表返回 gRPC `UNAUTHENTICATED`（状态 16）；同节点交付客户端使用自签证书指纹与有效令牌操作成功。 |

从同平台目录运行安装入口，按[安装说明](../user/installation.md#manage-plugins)放入节点本地离线包并展开调试客户端的插件管理区即可复现。两端测试均走正式卸载；Windows 核实无验收节点登记、进程、监听端口；Linux 核实客体服务已注销并回收专用容器、镜像、转发和测试文件，测试宿主原 `gsm-agent.service` 的 `MainPID=354074` 和 `active` 不变。

## 源码与验收边界

- Windows 整个工作区 74 项通过、2 项按设计忽略；`cargo fmt --all -- --check` 和严格 Clippy 通过。Linux 整个工作区 75 项通过，1 项按设计忽略。真实 Worker 进程回归覆盖普通停止超时不隐式强停、并发强停打断该代次卸载等待、退出前不删除文件与旧代次不得误杀新代次。SDK 测试覆盖有效握手才调用启动钩子、失败不发布就绪、停止钩子失败不伪报成功。
- 未做 ARM64 真机验收、正式 Panel、上传离线包、真实硬断电或系统管理员强杀 Agent 后对未知孤儿进程的恢复验收。框架联合换版与回退的兼容性预检、SemVer 上下界和 IPC 独立校验有局部回归，未在最终安装器另做整套框架降级和手工覆盖二进制复验。写入已接收后物理断线没有专门故障注入，不把客户端的无自动重放设计当成这项实测；公开语义见[协议](../constraints/node-protocol.md#plugin-management)。未用这次测试推断游戏或容器的管理能力。
