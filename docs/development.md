# GSM-agent 开发文档（唯一任务入口）

## 当前计划：R3a 独立 PTY 终端

**状态：已确定采用薄 Rust Runner + 系统 PTY，尚未实施。** 本轮只开发 Windows/Linux 原生 PTY：用户能打开一个真正的交互终端，离开后还能回到同一个程序。交付单位是可独立更新的 PTY 插件、持有活会话的本机 Runner、接通它所必需的流接口，以及现有调试客户端里的终端。**不开发游戏实例管理、普通进程插件、通用远程命令插件、Docker/Wine、远程日志服务、文件管理或正式 Panel。** 用系统 Shell 和持续运行的控制台程序验收 PTY，不借此做游戏启动器。

开发基线是 Agent 组件 `63554e7`（0.3.0 / API 1.2），不是主仓当前固定的旧组件 `6b9b334`。此前异步任务已实现、**未通过完整发行验收**：Linux 正式安装入口、两端浏览器实操、双异步插件并行等缺口见[原始实测记录](verification/async-tasks.md)。规划换轮不代表上轮发布通过。原生后端选型已确认，不需重新选型；这不替代对上轮发行门槛和下述宿主/SDK 最小改动范围的确认。开发模型不得以 PTY 测试抵销旧缺口，或顺手开展后续插件。

### 1. 选型：自己托管会话，不重写操作系统的 PTY

| 选择 | 能省下什么 | 对本项目的影响 |
| --- | --- | --- |
| 直接用 MCSManager/PTY | 已有跨平台 helper、标准输入输出及 resize；旧 Windows 的 WinPTY 值得作为特定程序的兼容对照 | 审阅的版本把终端字节接到 helper 自身的 stdio，独立控制管道处理 resize，不是重接原 I/O 的接口。即使用它，GSM 仍需一个不随 Agent/Worker 退出的所有者、输出续读、隔离部署及回执；还要维护外部二进制和 Windows 的 WinPTY 载荷 |
| **采用：薄 Rust Runner + 系统 PTY** | Windows 用 ConPTY；Linux 封装 `openpty` 或等价的成熟 Rust 封装，不自制终端驱动。网页用成熟 VT 终端控件（如 xterm.js），不自己画字符屏 | GSM 仅自管进程/句柄、会话身份、可重接 I/O 和版本化接口。代价是要实际验证两套平台适配、服务生命周期、背压和控制台兼容性；首轮不维护两套生产后端 |

对标的是 MCSM 的[按实例选择启动方式](https://github.com/MCSManager/MCSManager/blob/da1cb82382750bbceed0783e54269cdf994042a6/daemon/src/entity/commands/dispatcher.ts#L60-L75)、[逐键输入、窗口变化及离开终端](https://github.com/MCSManager/MCSManager/blob/da1cb82382750bbceed0783e54269cdf994042a6/daemon/src/routers/stream_router.ts#L36-L124)，不是其 Socket.IO、命令行拼接或退出策略。对照 helper 的[字节转发](https://github.com/MCSManager/PTY/blob/09fc369dfa278504831260de2771d7cbd98d01c4/cmd/start/start.go)、[控制通道](https://github.com/MCSManager/PTY/blob/09fc369dfa278504831260de2771d7cbd98d01c4/cmd/start/control_common.go)和[Windows WinPTY 实现](https://github.com/MCSManager/PTY/blob/09fc369dfa278504831260de2771d7cbd98d01c4/console/console_windows.go)。关闭网页不断进程不等于 Daemon 重启还能取回原终端。上述是源码对照，不是游戏兼容性实测。

**首版平台边界：** Windows 原生终端使用[系统 ConPTY（Windows 10 1809 / Server 2019 起）](https://learn.microsoft.com/en-us/windows/console/createpseudoconsole)，Linux 使用系统 PTY。此下限只针对原生 PTY 能力，不抬高空 Agent 的要求；首版不附带 MCSM/WinPTY 兜底。若必须支持更旧的系统或有原生后端不能交互的指定游戏，再用同一程序比较固定版本的 MCSM helper；若有可复现收益，另议为 Runner 内可选适配器。不要静默切成普通管道、运行时下载 helper 或把 `latest` 当作发行依赖。

### 2. 用户如何使用，谁持有进程

1. 用现有离线安装/插件管理入口选装并启用 PTY 插件（建议 ID `terminal.pty`）。在调试客户端选定节点 → **终端** → 新建：指定程序、独立参数、工作目录、初始列/行。标准模式不要求写 JSON。一次创建把程序启动在 PTY **内**，返回实例标识和本次运行标识。后续进程插件按实例选择普通/模拟终端，切换在**下次启动**生效；本轮不提供普通模式，也不把已经运行的管道进程转换成 PTY。
2. 从会话列表打开原终端。按键、方向键、Tab、Ctrl+C、粘贴送给程序；ANSI 颜色、光标及交互界面由终端控件显示。逐键输入不擅自加换行；如提供“发送一行”，只在该操作加行结束符。补全由 Shell/游戏提供，Ctrl+C 的效果由前台程序和终端模式决定，不等于关网页或管理器停止实例。改变窗口按**字符列/行**传给后端，显示真实结果。
3. **离开终端**只取消订阅；**停止此会话**是针对该运行代次的独立显式操作。程序自然退出返回真实退出状态。再次打开是 attach 同一会话，绝不能悄悄开一个新 Shell。网络或管理组件重启时界面可以短暂掉线；要保证的是**原进程和原终端不中断**，不是原 TCP/gRPC 连接不断。

| 层 | 持有及清理的资源 | 重载时做什么 |
| --- | --- | --- |
| 调试客户端 / Agent | 本地网页连接、已鉴权的 gRPC 流、路由 | 断流后只读刷新、按原 `RunRef` 和游标重连；不重放输入或创建，不把旧标签页发给新选的节点 |
| PTY 插件 Worker | 会话控制、版本化终端能力、到本机 Runner 的连接；不持有游戏/终端的唯一 OS 句柄 | 候选先与原 Runner 握手并探测，再切路由。退役、禁用、强停及 `on_stop` 只撤路由、断订阅，不向会话发 stop；重新启用后能列出原会话 |
| **独立 PTY Runner（每节点一个所有者）** | Windows 持有子进程、进程树 Job、`HPCON` 与两端 I/O；Linux 持有 PTY 主端、子进程/进程组，子进程有真实控制终端。持续读取输出，有界缓存并分配序号 | 无订阅、无 Agent、无 Worker 时仍运行并读输出；既不关闭 PTY 也不重启程序。通过节点私有的命名管道/Unix socket 认回所有者及原运行代次，不凭裸 PID、同名程序或旧记录认领 |

`RunRef = (instance_id, run_id)` 在一个节点内唯一。创建时绑定稳定的终端提供方与运行标识；重连按此绑定路由，不广播给所有插件后取第一个回应者。`run_id` 标识程序本次启动，不是 Agent 的 `boot_id`、插件 `generation`、会话列表下标或 PID。Runner 回报自身身份和实有会话；连接找错节点、旧代次已退出或所有者不在时，返回可区别的结果，不绑定“最新的那个”。并发恢复只允许一个所有者，所有者不可达不能误判成“没有会话”并再启动一份。**Runner 自身故障或主机重启不承诺还原活 PTY**；明确标失联/已结束或结果未知，不用新进程冒充原进程。

### 3. 只改哪些模块

- **可做成插件的部分：** PTY 创建、列出/查询、显式停止作为现有 `PluginService/Invoke` 的动作；SDK 发布 schema 和实际就绪能力。启动/停止若可能阻塞就走宿主持久异步任务，任务回执交付 `RunRef` 或实际停止结果；会话本身不长期占任务槽。创建带稳定操作键，所有者能按键查询；相同键和参数找回原运行、不同输入报冲突。回执不明先查，不另开 Shell。插件不读写任务 SQLite。业务、会话状态机、平台适配、IPC、网页渲染分别负责，不把业务写进 Agent。
- **纯 Worker 不够的具体原因：** [现有路由](../crates/node-api/src/server.rs#L104-L132)只接一元服务，[能力表](../crates/agent/src/node.rs#L32-L55)的 `streaming_methods` 为空；[Worker IPC](../crates/plugin-sdk/src/lib.rs#L34-L95)没有流，[高级客户端](../tools/dev-client/src/rpc.rs#L162-L169)也不发送流。把 PTY 放进 Worker，换代就失去句柄；为每次按键轮询 `Invoke` 或另开节点端口，都不是现有双向流契约。
- **提请确认的最小框架改动：** 同一监听和 Bearer 鉴权接通已定义的 [`TerminalService/Attach`](../proto/gsm/agent/v1/agent.proto#L187-L214)，按就绪插件动态发布/撤回流能力。SDK/Worker 协商可选的版本化流扩展，区分订阅、帧归属、取消和退役；只向协商成功的代次发新帧，控制回执不被慢流阻塞。热装后不用重启 Agent；无提供方不公布能力，已鉴权调用得到 `UNIMPLEMENTED`；已知但暂不可达的所有者报 `UNAVAILABLE`，错误运行标识报 `NOT_FOUND`，不新开程序。候选失败保留旧路由。用现有 API/IPC 版本兼容规则，保留旧一元、旧插件、TLS 默认和已显式选择的 h2c，不增加新的对外管理协议。降级框架前先撤新路由，降级不能终止 Runner；新插件对过旧框架显示不兼容。
- **同一终端插件，两种后端：** 插件的公共会话层按 `RunRef` 找到绑定的后端，提供版本化的附着、按键输入、输出续读、调整行列和离开接口。原生进程的创建和显式停止属于原生后端，不是每种终端都必须执行的动作。本轮只接**原生后端 → 薄 Rust Runner → 系统 PTY**。后续原生进程插件选择 PTY 时依赖此能力，普通管道不必依赖它。客户端始终只用同一终端界面和 `TerminalService/Attach`。
- **未来 Docker 怎么复用：** Docker 的交互终端功能可以依赖同一插件的公共会话层，由 Docker 插件提供 Engine 适配器，不复制终端插件，也不在宿主 PTY 里再开 Docker CLI。容器创建时按实例选择分配 TTY 并保持 stdin（`Tty=true`、`OpenStdin=true`）；容器和主进程由 Engine 持有。Agent 或插件重载后，适配器核对容器 ID **及本次运行代次**，再 [attach 原主进程](https://docs.docker.com/reference/cli/docker/container/attach/)；关闭终端不关主进程 stdin、不停止容器，断连期间无法补回的输出报缺口。未分配 TTY 的容器不伪装成可调整窗口的终端；[exec Shell](https://docs.docker.com/reference/cli/docker/container/exec/) 是另起进程，不是恢复游戏控制台。容器启停仍归 Docker 插件。本轮只定公共接口与职责，不实现 Docker 适配、专用跨插件调用或通用插件总线；已声明依赖不等于已有调用通道。

### 4. 平台、部署和更新的硬边界

- **Windows：** 用 [ConPTY](https://learn.microsoft.com/en-us/windows/console/creating-a-pseudoconsole-session) 创建控制台和子进程，由独立所有者维持输入输出与 [Job](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects) 句柄。不可把 Runner 或托管的程序放进 Agent/Worker 退出时会关闭并杀树的 Job，不能让父进程的 stdio 成为唯一控制路径。正常安装仍是当前用户后台进程，不引入 SCM、UAC 或常驻黑窗口。更新使用分版本载荷，不覆盖正在运行的 EXE。
- **Linux：** 用[系统 PTY](https://man7.org/linux/man-pages/man3/openpty.3.html)建立控制终端、前台进程组、初始尺寸和可验证的 resize。正式安装的 [Agent unit](../tools/setup/src/platform/linux.rs#L345-L356) 使用 `KillMode=mixed`；仅双 fork、`setsid` 或把进程放后台并不能逃出同一服务 cgroup。由现有安装入口预置独立、以节点低权限账户运行的 Runner unit/按需激活端点，**不与 Agent 联动停止**；空插件集不启动 PTY 业务。之后选装/热更插件不要求给 Worker 提权、手写 unit 或全局放宽 KillMode。开发会话与正式节点使用各自的所有者和 IPC，不能互认。
- **本地 IPC 与包：** Windows 管道限节点运行账户及必要系统身份，Linux socket 放在该节点私有目录，保护文件权限并验证对端、节点和协议版本；不向网络开放 Runner，不新增命令/路径/IP 白名单。程序及参数分开传递，只有用户明确选择 Shell 才解释命令字符串；输入/屏幕内容不写入普通运行日志，终端控件不因收到控制序列就执行网页脚本或自动打开外部资源。优先复用[单入口插件包](../tools/dev-run/src/release.rs#L573-L596)：同一经过校验的插件可执行文件分 Worker/Runner 两种启动模式，由安装/激活层为所有者保留**不随 Worker 卸载的、按摘要分版的副本**。低权限进程不修改系统单元。若必须扩展清单/引入新组件，先说明最小增量、独立更新和旧包兼容，再确认，不把未校验 helper 塞进包里。
- **活跃会话优先：** 更新插件只替换 Worker；新 Worker 必须能和原 Runner 协商，失败不切走旧版。Runner 自身需更新时另行暂存，待会话全部结束再切；不兼容时明确提示或回退，不借重载杀进程。禁用仅撤入口；卸载或彻底清理若会丢失唯一管理路径/活会话资源，列出受影响会话并停止本次删除，允许重新启用原入口、显式停止后再卸。不静默级联，不改现有插件依赖检查，不清理其他节点的资源。

### 5. 传输语义和实施顺序

1. **先验所有权。** 先用两个平台的实际托管方式启动一个带状态的控制台程序，证明 Worker 换代和 Agent 真正停止/再次启动后仍能重接、输入和改变尺寸；再接网页。若做不到先修所有者边界，不做一个能显示输出但会丢进程的演示。
2. **接通协议与能力。** `Attach` 的首帧为 `open(run, after_seq?)`，后续帧只作用于该流绑定的运行。发送 `attached` 后按 `seq` 回放 `after_seq` 之后的可用输出并接续实时输出，避免回放/实时交界重复或遗漏；缓存超出发 `gap(first_available_seq)`。终端输出保留字节/ANSI，不按行切包或假装能分别还原 stdout/stderr。无人读、慢读或大量输出时，Runner 继续排空 PTY，慢订阅有界并可重新附着。
3. **区分输入、resize 与停止。** `accepted_input_id` 只确认该流对应字节已被后端接收，不证明 Shell 执行成功；`resized(id, applied, cols, rows, error)` 对应实际平台调用，失败回真实原因。控制帧按同一会话串行处理，回执只给原流；多窗口明确显示有效尺寸（例如取活动交互窗口的最小列/行），退出的订阅不继续影响 resize。旧流/连接取消/Agent 退出只关订阅，不阻塞 Worker 排空，不发送 EOF、退出键或停止；未确认输入不自动重发。只有进程真实结束才发 `exited`。
4. **接到现有入口。** 网页标准模式通过本机调试客户端 WebSocket ↔ 现有节点 gRPC 展示真终端；使用同源回环和既有节点选择，不下发节点令牌。高级模式可对同一节点打开 `Attach`、显式发帧并看真实事件，切换模式不重开程序或重发输入。只接此流；不启用 `FollowLogs` 或文件服务。将插件登记到 Cargo 工作区、构建清单和同目录离线安装路径；终端静态资源随包可离线用，不依赖 CDN。

### 6. 开发模型的验收与收尾（均待执行）

先做会话键/代次、游标/缺口、回执归属和平台适配局部测试，再用最终 Windows、Linux x86_64 离线包、正常配置、安装入口和实际浏览器操作。Windows 用隔离当前用户环境；Linux 用指定测试机 `192.168.10.66` 的 `/root/Code/GSManager4` 独立测试目录及隔离 systemd 环境，不覆盖已有 `gsm-agent.service`。解包裸跑、PID 文件、描述符编译或网页截图不替代以下证据。

| 场景 | 两端都需要看到的结果 |
| --- | --- |
| 选装与真实交互 | 空节点可用但无终端能力；热装并启用后可从标准模式打开原生 Shell。改变行列由子程序读回，与回执相符；测试中文、方向键、带补全的 Shell 中的 Tab、ANSI、Ctrl+C 和含空格/引号的程序参数。高级模式实发帧与标准模式对照；错令牌、错代次、无效尺寸明确失败，不影响相邻合法操作 |
| 客户端离开、断网、慢订阅 | 用控制台程序在内存保存随机挑战值，持续输出递增计数，并能回答输入/实际尺寸。关最后一个标签页再开、慢读至淘汰后重连，取回同一挑战值；历史可用则续读，仅被淘汰部分报缺口，不无限积压。断连时的一次输入不因重连重复执行 |
| 插件重载、失败及恢复 | 同包重载、更新、候选握手失败、强停/重新启用 PTY Worker，另测无关插件重载。同包换代时 `boot_id` 不变、PTY Worker 的 `generation` 变化，Runner 身份、`RunRef`、原程序启动时间和无关 Worker 代次不变。原挑战值、持续计数、新输入与 resize 均有效；坏候选保留旧路由，不终止托管子进程 |
| Agent 重启/更新及异常退出 | 通过正式管理入口停止 Agent，保持停机一段时间再启动；再做实际 Agent 更新和仅对已核对测试 Agent 的异常退出。新 `boot_id`、原 `node_id`、原 Runner、同一 `run_id`；离线期间计数实际推进，在原内存状态上继续输入、收输出和 resize。Linux 核验独立 unit/cgroup，Windows 核验原进程树及控制台仍能交互；不能靠自动拉起新 Shell 通过 |
| 显式结束与清理 | 创建第二会话；停止/自然退出第一会话，收到真实退出信息，旧 `RunRef` 不会指向第二会话。测试活动会话阻止破坏性卸载、Runner 不兼容及失联不伪报接回。验证旧同步/异步 Worker、无插件和回退；显式结束剩余测试会话，再卸载并核对所属进程、端点、系统登记和测试目录已清理、正式节点基线不变 |

遵守[本仓规则](../AGENTS.md)、[交付约束](constraints/delivery.md)、[节点协议](constraints/node-protocol.md)、[调试客户端](constraints/dev-client.md)和[安装管理约束](constraints/installer.md)。开发完成只更新[统一使用文档](usage.md)，写明实际用法、恢复/停止、版本、两端结果及未通过项；不另建本轮任务书、教程或结项报告。未实测不写成已支持。验收通过后清掉本入口的本轮任务正文，只留状态与导航；下一轮仍在这里原地替换，不保留上阶段任务副本，不自动立项。
