# GSM-agent 开发文档（唯一任务入口）

**基线：7af7b2c。负责人确认 R4d 已验收并切换本轮；继续保留[统一使用文档中的既有实测证据](usage.md#file-manager)，不凭确认补造包摘要或测试结果。**

[交付约束](constraints/delivery.md) · [节点协议](constraints/node-protocol.md) · [安装管理](constraints/installer.md) · [统一使用文档](usage.md)

代码改动完成后，交付本任务对应的平台安装套件或独立编译文件，并分别报告构建、交付和验证状态。执行本次任务明确要求的验收；未列明的运行实测默认不执行。标为「待验收」的用例只保留记录，本次不执行，除非负责人另行要求。

## 已交付：Windows 单机首装回环试绑误超时

Windows x86_64 签名套件及同批入口已构建交付，8 项监听回归通过，未做真机安装实测。见[统一使用文档](usage.md#windows-单机首装提示-1270014941-试绑超时)。

## 已交付：开发启动器自动签名与首装默认项

Windows/Linux x86_64 开发工具和同批签名离线套件已构建交付，未做运行实测。使用、回退、制品摘要和自动化结果见[统一使用文档](usage.md#dev-auto-sign-install-defaults)。

## 本轮 Agent 子任务：实例 CPU 绑定、Docker 网络与停止输入

按 [Panel 当轮任务](../../GSM-panel/docs/development.md)联动，仅适配原生与 Docker 插件。既有 Steam 实机验收另保留在 [Panel 使用文档](../../GSM-panel/docs/usage.md)。

- **纯插件，内核无改动。** 复用 `PluginService/Invoke`、动态 schema 和现有实例存储；不用 Shell 包装命令，不修改 SDK、公共 Protobuf、宿主授权或安装前置条件。两插件仍可独立更新。创建、编辑和高级调用通过 `instance.save` 配置 `config.cpuCores`（如 `[0,2,4]`）；编辑省略保留，`[]` 解除。普通进程和 Docker 下次启动生效，PTY 不绑定；重复、小数、越界值和无法落实的绑定不能静默放宽。独立 Runner 持有原运行，Windows 在恢复前核对单组 Job 掩码，Linux 在 exec 前设置并回读亲和性（后代继承初值，不是防程序自行改绑的隔离边界）。旧 Runner 有活动运行时保留，排空后重载；通过 `instance.controlCapabilities.cpuCores` 识别。
- **Docker。** `config.networkMode` 支持 `bridge`（缺省、面板首版）和 `host`，编辑省略保留。host 会使端口发布失效，只拒绝 host 与非空端口映射的组合，bridge 仍可映射。插件负责 Engine 请求、核验配置及容器复用，不修改 Steam helper。回退前在新版解除绑定并恢复默认网络，排空运行和在途任务，不用旧插件覆盖含新字段的定义。
- **停止。** 面板将独立 `^C` 行编码为单字节 `0x03`，不补 Enter。原生 PTY 走 `instance.stopGracefully`、Docker 主终端走 `instance.stop`，两者的 `stopInput` 仍按原字节写入，不拦截字面文本或改发 Shell 信号。沿用持久任务及原实例、运行代次、所有者校验，断线不撤销，结果未知先查原任务不重放。
- **交付。** 运行插件局部逻辑回归，核对配置兼容、代次、错误和引擎映射；构建 Windows/Linux x86_64 插件更新包及同目录入口，核对摘要。只交付不安装、不连节点、不做真实运行实测。

## Steam 公开分支查询与指定分支部署（`steam.deployment` 0.1.8 / `process.docker` 0.2.13）

Agent 独立候选：源码已对齐 `origin/main` `8d761a8`，发行包尚未构建；自动化验证结果（含跳过项和变基前的失败记录）见[使用文档](usage.md#steam-branches)。字段依[交付约束](constraints/delivery.md)。

- **任务、阶段、所属仓。** GSM-agent，在 `9c989f7` 的 `steam.deployment` 0.1.7 / `process.docker` 0.2.8（应用配置预取）之上：管理员部署前查看目标 AppID 的公开分支，并在安装、更新、校验、重装时显式指定分支。未指定分支时发往 SteamCMD 和 helper 的请求格式同旧版；另对全部部署新增安装清单核对，清单缺失、损坏或编码非法时返回结果未知。本次不做正式 Panel 页面、市场清单、需要密码的分支、自动创建实例，也不改 Agent 内核、公共 Protobuf、宿主授权或安装前置条件。
- **用户路径。** 标准 Panel 页面留待 Panel 接线。高级模式先调 `environment.get` 读取 `inspectAppInfo`、`betaBranch` 能力位，提交 `branches.submit {appId}` 登记宿主持久任务，用 `TaskService` 轮询 `branches.list` 取得分支列表，再在 `deployment.submit` 的 `game.branch` 填入分支并轮询 `deployment.run`；成功回执带实际安装的 `branch`。各步失败回执、能否重试及回退见使用文档。
- **纯插件方案。** 复用 `PluginService/Invoke`、宿主持久任务、协作取消、任务进度和既有 `steam.deployment.helper` / `maintenance` 桥接契约（版本不变，只新增 operation 内的可选字段与阶段）。发布 `steam.deployment` 0.1.8（Windows、Linux x86_64）与 `process.docker` 0.2.13（Linux x86_64），可独立安装、更新、禁用和重载。代价：Linux 要同时更新 `process.docker` 才开放分支查询与指定分支下载，旧 helper 只能完成未指定分支的部署；Windows 直接使用节点私有 SteamCMD，没有这项依赖。
- **替代方案与框架影响。** 内核无改动。
- **节点协议。** 控制操作复用 `PluginService/Invoke`，任务提交与查询复用 `TaskService`，没有文件字节传输。请求侧只新增可选的 `game.branch` 和 `branches.submit` / `branches.list`；发往 helper 的 `stage.branch` 未指定时不序列化，0.2.8 仍能解析；回执新增 `betaBranch`、`inspectAppInfo` 能力位，旧插件忽略未知字段。超时、连接失败和 helper 未确认支持可以稍后重试；停机未确认、安装清单缺失、损坏或编码非法、目录身份改变返回结果未知，先 `operation.get` 或 Linux `operation.reconcile` 核对原任务，不重发。断线不撤销已受理的任务，也不盲目重放。
- **模块设计。** 入口 `worker` 负责装配与 schema；`service` 表达用例（分支查询、分阶段下载、目录占用与账号租约）；`drive` 解析输出并限时确认停机；`steamcmd` 负责输出分帧与进度信号，`app_info_print` 的引号元数据不算进程信号；`linux` / `windows` 是系统适配；`launch` 负责 Windows 启动准备与临时目录清理责任的交接；`vdf` 解析应用元数据与安装清单。公共契约在 `gsm-steam-maintenance`（`Stage::InspectAppInfo`、`Download.branch`、`is_valid_branch`）；Docker 侧由 `process.docker` 的 `steam_helper`（`inspectAppInfo` 阶段）和 `reconcile::steam`（能力位）承担。资源归属：匿名运行目录在该阶段下载确认退出后由当前调用清理，停机未确认时保留待核对；分支功能不额外清理账号缓存或游戏目录。可独立验证的用例：分支名校验、元数据与清单解析、能力位、两阶段清理、取消与超时、准备线程与调用方的清理交接。
- **已知风险与正常用法。** 分支名被 SteamCMD 当作开关：`is_valid_branch` 拒绝 `-beta`、`+quit`、含空白、非 ASCII 和超过 64 字符的名称（`InvalidArgument`），放行 `public`、`beta-1.2_pre`。损坏清单被误判成 public：`UserConfig` 是字符串、`BetaKey` 是对象、结构截断或编码非法时返回结果未知，放行缺省或空 `BetaKey`（按 public）。请求分支未生效：清单与请求不一致时返回 `[STEAM_BRANCH_MISMATCH]`，已下载文件保留，不自动改用 public。helper 过旧：提示将 process.docker 更新至 0.2.13 或更高版本，不影响未指定分支的部署。
- **运行中状态。** SteamCMD 或 helper 进程由插件任务持有；取消或到达执行截止点时只向原 helper 发控制事件并限时确认停机，不另起 helper，返回后也不再拉起进程。未确认停机即结果未知并保留运行目录：Linux 临时目录名由任务确定，`operation.reconcile` 在收到 `cleaned` 后精确清理；Windows 准备线程从不启动进程，调用方被丢弃时由调用方守卫或准备线程其中一方清理，回调至多一次。
- **标准/高级客户端和安装器。** 调试客户端与安装器本轮不改；发行清单更新上述两个插件版本。正式 Panel 的分支选择与实例保存归 Panel 仓后续轮次。
- **编译交付。** 目标 Windows x86_64 与 Linux x86_64：`steam.deployment` 0.1.8 的插件更新包及同目录安装入口，Linux 另含 `process.docker` 0.2.13。当前为源码候选，尚未出包。
- **验证范围。** 构建与静态核对：改动文件的 Rust 格式检查、`git diff --check`、Windows 目标 `cargo check --tests`。局部自动化：`gsm-steam-maintenance`、`gsm-plugin-steam-deployment`、`gsm-plugin-process-docker`、`gsm-agent -- --test-threads=1`。默认不做运行实测：不运行真实 SteamCMD 或 Docker helper，不安装到任何节点。

## 既有状态：插件配置可视化

Agent 0.8.0 / API 1.8 已交付 Windows、Linux x86_64 离线套件，本轮约定的 Windows 浏览器与 Linux 配置拒绝回退隔离用例通过。使用方式、失败恢复、文件摘要和未实测范围见[统一使用文档](usage.md#plugin-config-verification)。以下既有 R5 事项未在本轮重开或追加验收。

## Linux 独立 PTY 节点重启后恢复

`terminal.pty` 0.1.1 已构建并交付 Linux x86_64 单插件包，未做正式安装或整机重启实测。[升级、回退、制品与验证状态](usage.md#linux-pty-reboot-recovery)。

## R5：实例资源与节点包维护（既有范围及待验收事项）

### 1. 实例资源（先交付）

- 用户在实例配置中选择可选 CPU、内存与任务数上限；标准模式实例详情显示实时资源、高级模式可发送同一查询或订阅。Linux Docker 还报告 Engine 提供的磁盘和网络计数；Windows 普通进程用 Job、Linux 普通进程用逐运行 cgroup v2。内存、任务数的系统口径明确标注；初次采样无 CPU 差值、节点缺权限或指标缺失时不显示成零。不加入 PTY、资源历史库、热调限或停止/重建正在运行的实例。
- `PluginService/Invoke` 复用已有保存、启动及持久任务；新增 `instance.resources.get` 短只读动作。限额可选且空值不改变原配置摘要。真正实时回传不以页面轮询冒充：同一管理监听、认证和 `gsm.agent.v1` 增加 `ResourceService/Watch` 服务端流，复用 SDK 信用背压和就绪 Worker 选路，新增一种协商的方法，不改变既有 RPC、字段号、帧形状及旧插件行为。快照和采样可纯插件，现有公共 API 没有资源专用流，最小框架增量只负责转发、能力发现、取消与校验。缺能力时继续既有业务；回退不能丢失已存限额或让已限额实例无约束运行。
- 资源请求绑定提供方与 `(instance_id, run_id)`；Docker 另核对 Engine、容器 ID 和启动时间，原生 Runner 核对进程所有权。限额未生效却报告成功、零值或溢出导致 OS 意外解除上限、旧代次串入新代次均须防止；紧邻放行用例是未填限额、有效精度内的值与原代次。关页或断开只撤订阅，重连核对原代次、不重发历史样本。Engine API 与 Job/cgroup 归对应插件和 Runner 所有；Agent 不持有容器或游戏。Linux 正式首装及存量“更新运行环境”维护独立 Runner 的 cgroup v2 委派，核验控制器；旧 Runner 有运行时保留它，待排空后换代，不把 Worker 热换冒充 Runner 换代。
- 验收：局部边界、旧配置、警告/限额不符、跨代次、取消与回退先行；最终包在 Windows 隔离环境和规定 Linux 测试机真实负载验证 Job、cgroup 与私有 Docker Engine 的实测限制，覆盖控制器缺失、无约束对照、Agent/Worker 重启、开发存量升级与正式首装/更新运行环境。真实客户端标准/高级模式核对订阅及关闭行为、核查原批次持续输出与清理。

### 2. 包直传、插件热更新与 Agent 本体更新

- 客户端管理页选完整平台包或独立插件包，点一次「上传并更新」，节点收齐后自动准备并应用。完整包先更新 Agent，再用同一归档重新检查并更新适用插件；仍允许高级模式按组件分别操作。未适用的组件说明原因；节点身份、凭据、配置和运行数据保持原样，不支持首装远程空机器、自动联网更新或从包申请新宿主权限。
- 不依赖 `file.manager`，空插件集也可管理。现有插件安装只接受本地候选，现有文件传输绑定业务路径和就绪插件；纯插件不能可靠替换 Agent 本体，也不能在待升级 Worker 消失后负责回退。框架增量限于包传输控制、私有暂存、归档完整性验证及维护事务；复用同监听的短期单次 HTTP(S) PUT，默认 HTTPS，不自动降级，不接受任意写入路径，不经客户端或面板中转。用 gRPC 申请票据、提交准备/应用持久任务并查询；解包和安装不占住同步 RPC，复用现有插件兼容检查与热切换，不让外部进程写任务 SQLite。传输中断、过期或摘要失败不产生可应用候选；应用受理后断线可按原标识核对，不盲目重放。
- 远程更新沿用节点管理认证，不要求发行签名或公钥；仍验证摘要、平台、依赖及解包边界，拒绝损坏、错平台、越界或未收齐的包。允许节点显式启用的 HTTP 直传，不把 HTTPS 自动降级。Linux 管理程序由本机安装器保护，不给 Agent/插件通用提权。独立更新器由唯一安装入口部署，负责 Agent 跨重启交接、验证实际健康与失败回退，不执行包内维护命令或改变系统授权；Windows 保持原安装用户且等待旧进程退出。现有本地离线入口可继续使用和恢复，暂存数据不进入旧离线候选扫描，不改旧插件协议。插件已有的宿主前置条件必须满足；需配置时由统一入口处理，不能伪报完成。Agent 本体切换只断管理连接；不关停 Runner、TTY、容器或游戏。
- 验收：用最终 Windows/Linux 同目录包和真实客户端覆盖空插件节点上传、独立插件热换、坏候选保留原版本、无签名完整包一次更新及高级按组件更新、HTTP 直传、重复提交、断流与摘要错误、失败自动回退和本机恢复；证明游戏/终端同一批次持续，核对任务和节点身份不变。开发与正式两条路径均走正常流程，记录制品摘要、结果和清理，不用夹具替代发布验收。验收通过后只保留状态导航，使用与证据写入统一使用文档。

### 3. 本机 GSM 组件全停

- 正式管理菜单的停止关停本安装的 GSM 进程；开发主菜单增加独立全停，只关停当前工作区管理的 GSM 进程，不跨其他工作区或正式安装。原有仅停开发会话、Agent 重启和更新保留独立运行的语义。全停不停止游戏、系统 Docker 或容器，不撤销授权或改变开机启动；独立 Runner 持有活动原生实例或 PTY 时先提示用户结束对应运行，不能用按名称强杀替代。
- 这是节点外的本机运维操作，纯插件无法停止承载自己的 Agent 并核验离线收尾。安装器和开发工具编排，Agent 本机 CLI 仅复用已登记插件所有者的身份检查及空闲退役，不改宿主运行业务、RPC、Worker IPC 或插件协议。Linux 通过已校验的 systemd 登记暂停激活单元与执行器；客户端只按已核验的本机身份退出，不使用同名进程通配。运行状态或进程身份不能确认时报告原因并允许重试。
- 待验收用例：两端分别从正式、开发入口停止 Agent、Worker、空闲 Runner 和调试客户端；Linux 额外核对文件执行器及激活单元和重新启动恢复；拒绝强停有活动实例或终端的 Runner，放行相邻的空闲 Runner；无关同名程序、其它节点、Docker 和数据不受影响。依负责人要求，本次构建交付包，但不运行测试、不启动服务、不执行菜单停机。
