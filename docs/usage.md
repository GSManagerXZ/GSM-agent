# GSM-agent 使用文档

从这里安装节点、管理插件、连接调试客户端、使用实例、终端和文件管理。Windows 与 Linux 使用相同的菜单编号。各功能的可用范围以相应版本和实际验证为准，R4a 出站联网的验收不替代 R4b 文件管理或浏览器直传验收。

[首次安装](#install) · [更新、启停和卸载](#update) · [插件管理](#manage-plugins) · [连接调试节点](#client) · [进程实例](#instances) · [原生终端](#terminal) · [异步任务](#async-tasks) · [文件管理](#file-manager) · [出站联网与传输 SDK](#network-egress) · [底层 CLI](#manual-cli) · [开发菜单](#development-menu) · [验证范围](#verification)

<a id="install"></a>

## 首次安装

1. 从可信来源取得同一平台、同次发布的**压缩包和安装入口**，放在同一目录。Windows 双击 `gsm-setup.exe`（配 ZIP）；Linux 执行 `bash gsm-setup.sh`（配 TAR.GZ）。不要解压，不需要网络下载、Git 或 Rust。安装器从自身所在目录读取包，不要求特定包名；有多个可用包时会列出让你选。组件和 SHA-256 由包内 `release-manifest.json` 描述；摘要检查不能替代对来源的信任。含 Agent 的包还提供 `docs/agent-descriptor.bin` 供 gRPC 调试。
2. 选 **4 从同目录离线包安装**，核对平台、安装位置和组件。首次回车默认选 Agent、调试客户端和兼容的随包插件；可取消个别或全部插件。示例插件默认装入但**未启用**。首次至少选 Agent，输入 `y` 才应用。选本机可信账户控制的目录，不用共享临时目录、游戏数据目录或可被其他账户替换程序的位置。
3. 看到健康检查通过后可以关闭菜单。Windows 用**当前用户**在后台运行，不主动请求提权，不是系统服务，不保证无人登录时开机启动。用管理员窗口（包括 Windows Server 的内置 Administrator）打开安装器时，会显示警告，但仍可安装和管理。本次操作启动的 Agent 及其插件继承管理员权限；只使用可信的离线包、插件和节点客户端，不需要提权时建议从非提权窗口启动。已经在运行的 Agent 不会因重开菜单而改变权限。Linux 用 systemd 和专用低权限账户；安装/管理服务时按脚本提示授权，服务账户需能穿过安装目录的上级目录。不必为各 Worker 单独开终端。
4. 默认管理地址是 `https://127.0.0.1:4941`。其它电脑需连接时，在 **7 高级设置 → 2 网络设置** 指定监听端口、地址和客户端可达的公布地址（例如 `https://192.0.2.20:4941`，请换成实际节点）。默认自动生成自签证书，不需要手工办证书。仅在可信内网或加密隧道中确需明文时，显式选择 HTTP/2 明文，改用 `http://` 并留空指纹；令牌仍必填，但令牌与数据不会加密、也不验证对端身份。服务不会从 HTTPS 自动降级。按提示确认重启，再导出匹配的接入信息。

<a id="update"></a>

## 更新、启停和卸载

- **选装/更新**：放入新包，重开同一入口选 **4**。已有安装直接回车表示不更改。按每项的已装版本、包内版本、构建摘要和兼容性明确勾选；同版本不同摘要也可能是新构建。未选的组件、包中没有的组件都保留；损坏载荷不应用，不下载替代包。只更新插件只替换相应 Worker；只在 Agent 本体变化时重启原本在运行的节点，已停止的节点不会因为更新而启动。
- **无包管理**：保留新版安装入口即可。`1` 看真实状态，`2` 启停/重启，`3` 重载，`5` 管理插件，`6` 卸载，`7` 高级设置，`9` [更新运行环境](#engine-access)，`0` 退出。开发菜单不管理正式安装。
- **完全卸载**：先关闭调试客户端，从 **6** 核对并确认。移除程序、后台登记、插件及本节点凭据；保留日志、客户端资料、导入文件和无关数据。Linux 保留锁定的服务账户 `_gsm_agent`，防止原 UID 被重新分配。已复制到其它机器的接入信息不由节点远程清理。不要删除整个安装父目录。

<a id="manage-plugins"></a>

## 启用、更新、禁用和卸载插件

安装入口选 **5 管理插件**，或在调试客户端选择目标节点后展开 **插件管理**。启用 `demo.echo` 即可试用回显；另一个独立示例是 `demo.identity`。禁用保留文件、配置和禁用选择，重启后不自动启用。正常停止会等待收尾；只有核对了指定节点启动标识及 Worker 代次后才明确强停。强停会使在途操作的结果不明，不会停止 Agent 或无关插件。卸载先禁用、确认退出，再清理自己的载荷；显示“卸载未完成”时按原因重试。

**Windows 旧 Worker 阻塞卸载：** 若上一轮卸载提示无法确认 Worker 退出，并显示“卸载未完成”，先仅更新 Agent 本体，再从 **2 → 2 停止 Agent**，回到 **5 → 3 卸载一个插件**并重新确认该插件。只在节点状态独占时检查保留的本机 NTFS 载荷，不启动或强停旧 Worker，也不替代独立所有者检查。仍在运行、缺失或无法验证的载荷会阻止继续；此流程只用于由安装器管理、未手工移动或替换载荷的节点。不要手删 Worker 标记。Linux 的旧标记不使用此映像检查。

从调试客户端安装插件时，由节点管理员先把可信离线包放入节点的 `<安装目录>/state/plugin-packages`（无需解压），保留节点状态目录的账户和权限。刷新候选并点击要安装的那一项；节点不自动执行目录中的包，不带装其余组件。平台/架构、Agent 版本、IPC 或依赖不满足会显示具体原因；按提示先启用所需依赖、反向处理依赖者，或提供对应平台/版本的包。安装完成可移走离线包。

管理接口自 Agent 0.2.0 提供。高级模式的 `ListPlugins` 请求为 `{}`；写操作的 `requestId` 关联回执。除 gRPC 状态外还要看 `applied` 与 `problem`。断线无回执先刷新实际状态，不直接重发。

<a id="plugin-configuration"></a>

### 插件配置和重载（Agent 0.5.0 / API 1.4）

1. 在节点安装入口选 **5 管理插件 → 4 启用插件**。提供配置的插件首次启动时会写入默认 UTF-8 JSON。在 **1 查看状态与版本** 查看对应的本机配置路径。文件位于 `<节点状态目录>/plugin-config/`，名称为插件 ID 的 SHA-256 加 `.json`，与安装的包版本无关。没有配置声明的插件（如 `terminal.pty` 和 `demo.echo`）无需准备文件。启用后修改 `demo.identity` 的配置为 `{"label":"我的节点"}`，可以用调试客户端的 `identity` 动作验证当前值。
2. 保存文件后，从安装入口选 **5 → 2 重载一个插件**，输入插件 ID。也可以在调试客户端的 **插件管理** 列表中点击 **重载**；高级模式用 `PluginManagementService/ReloadPlugin` 发送 `{"requestId":"reload-01","pluginId":"demo.identity"}`。配置由节点本地文件读入，管理请求只携带插件 ID 和请求号。
3. `demo.identity` 在原 Worker 内验证和应用，新 `label` 生效而 `workerId` 与代次保持。没有专用钩子的插件会停止旧 Worker 并确认退出，再启动同包的新代次。依赖者可能短时无法接受新请求。PTY 管理流断开后按原 `RunRef` 恢复，独立 Runner 继续持有终端。包更新和回退仍先让候选 Worker 就绪再切换。
4. 自定义钩子失败时配置快照保留原值。默认停启过程中，停止未确认会阻止启动新代次；已停而重新启动失败会显示“已启用、未就绪”。按回执修复本机配置后重新重载。已禁用的插件用启用操作读入配置。管理回执丢失后先查看实际状态或插件输出，原位重载成功时代次也会保持。

**插件作者**使用 `PluginConfig::new(default)` 定义一份可序列化的配置，选择 `Hooks::with_config(config, validate)` 和默认停启，或选择 `Hooks::with_config_reload(config, validate, apply)` 注册原位应用。`apply` 取得两个 `Arc<T>`，分别是旧值和候选，成功后 SDK 才发布新快照；普通动作通过 `current()` 读取快照。无文件需求的插件也可单独用 `Hooks::on_reload`。每个 Worker 选用一种重载钩子。钩子需异步让出执行权并可取消，三秒内完成；外部资源先准备，成功时再切换。配置上限 256 KiB，校验失败不会覆盖磁盘文件。日志和回执请勿携带配置秘密。

升级框架时使用同版安装入口。旧安装器以代次变化判断重载，原位重载可能被它误报失败。回退到旧 Agent 前先禁用或使用兼容旧框架的插件版本。保存配置备份，升级、回退及卸载均保留本机配置文件。

<a id="client"></a>

## 连接调试节点

**打开网页。** 安装入口选 **7 高级设置 → 5 前台启动调试客户端**，或独立运行 `gsm-dev-client`（Windows 为 `gsm-dev-client.exe`）；管理远程节点不需要本机有 Agent。用本机浏览器打开程序打印的 `http://127.0.0.1:<端口>/`，此端口不是 Agent 的 gRPC 端口。只在信任本机用户和程序的环境运行，不共享网页或公开转发。`/health` 只表示网页就绪；节点连接以实际节点标识、Agent 版本和启动标识为准。

**添加、切换和移除节点。**

1. 在目标节点安装入口选 **7 → 3 节点接入信息**。默认 Linux 文件位置是 `/opt/GSManager/state/connection-info.json`，自选安装位置时是 `<安装目录>/state/connection-info.json`。`endpoint` 是地址，`fingerprint` 是证书指纹，`token` 是秘密令牌。不要截图公开、发到聊天、写进命令行或放宽权限。
2. 在本机网页展开 **添加节点**，填名称、客户端可达的地址、适用的指纹和令牌，点 **验证并添加**。自签 HTTPS 需要指纹；系统信任的证书可留空；仅显式使用明文的节点用 `http://`。令牌框在提交后清空，网页不持久化或读回。失败不自动试另一个节点。成功后在 **当前请求目标** 显式切换；不同标签页独立，移除引用不停止节点。
3. **已有接入文件**：可在网页选择“从 JSON 文件导入”。只把受保护的副本放到页面显示的专用目录（可用 `--import-dir <dir>` 指定）；Linux 目录 `0700`、文件 `0600`，Windows 仅本账户等必要身份可读。默认使用节点状态或接入文件旁的 `dev-client-imports`；独立模式使用当前账户的客户端状态目录。同名文件可改副本名；网页不能读回内容。刷新列表、选文件并验证。移除文件引用不删除原文件；移除手填节点会删除客户端保存的对应凭据。凭据变化后只允许重新连接原节点标识。
4. **命令行可选项**：`--state <节点状态目录>`、`--connection-info <受保护的文件>`、交互终端的 `--enter-node` 可设置启动节点。若用 SSH 主机上的客户端，可设 `--listen-port 18433`，再从浏览器所在机器执行 `ssh -N -L 127.0.0.1:18433:127.0.0.1:18433 user@ssh-host`，打开 `http://127.0.0.1:18433/`。保持地址和端口一致，不把回环客户端变成共享站点。

**两种模式共用一个真实节点。** 标准模式选择 `demo.echo / echo`，填文本，点“运行”看原文、版本、代次和请求号。“查看原始请求”只切换视图，不会再执行。高级模式选已实现的服务/方法，编辑 Protobuf JSON、metadata 和 deadline 后手动发送；metadata 的值是字符串或字符串数组，`-bin` 项用标准 Base64，不可覆盖鉴权头。区分编码失败未发送、TLS 错误、`UNAUTHENTICATED`、插件不存在和业务失败。已实现的异步任务方法见下节。**描述符中列有终端、日志和文件方法，不等于该节点已经支持。**

刷新能力可看到插件切换后的真实代次；切换目标不重发请求。每标签页最多保留 30 个脱敏回执；刷新即清空。关闭浏览器不会结束调试客户端；在启动它的终端按 Ctrl+C 或用对应开发菜单停止。程序内置网页，不用安装 Node.js。

<a id="terminal"></a>

## 原生终端（R3a）

1. 在离线包选装 `terminal.pty`，再从 **5 → 4 启用插件**。该插件需要 Agent 0.4.0 / API 1.3，目标为 Windows、Linux x86_64；Windows 原生 ConPTY 要求 Windows 10 1809 / Server 2019 或更高版本。未启用时空 Agent 不启动 Runner，不提供终端能力。
2. 连接目标节点，在网页的 **终端 → 标准模式** 输入节点上的程序、独立参数、可选工作目录和初始列数、行数，提交 **创建会话**。创建先返回持久任务；任务成功后选择该会话并点 **打开 / 恢复**。输入的是程序名和分开的参数，不是 Shell 命令行；需要 Shell 解释时须明确选择 Shell。
3. **离开终端**和关闭网页只退订。重新选择原会话会附着同一个 `RunRef`；在原页面重连时从已消费的序号恢复，淘汰的历史输出用缺口说明。**停止此会话**是独立的持久任务；自然退出也有真实退出信息。未确认的输入不自动重发，创建回执丢失先点 **查询原任务**，不要另建同样的会话。
4. **终端 → 高级模式**直接收发 `TerminalService/Attach` 的 Protobuf JSON，和标准模式共用同一连接与运行；切换本身不派发控制帧。可选择运行后载入 `open` 帧；附着后发送 `{"resize":{"id":"1","cols":91,"rows":31}}`，或发送带 Base64 数据的 `input` 帧。`id`、`afterSeq` 和输出 `seq` 使用十进制字符串。输入确认只表示 Runner 接收了字节，窗口以实际 `resized` 回执为准。

热换或禁用插件只影响订阅和入口；停止或重启 Agent 不自动停终端。更新 Worker 时先和现有 Runner 协商，失败保留原路由。Runner 自身退出或主机重启不承诺恢复活 PTY；先核对原会话和故障原因，不因连接失败就重做原操作。需要降级框架时先撤终端路由，保留原 Runner 和状态，恢复兼容版本后才可重新接入。活动或所有者状态未确认时，卸载应拒绝；不要手工删除节点状态目录或按裸 PID 终止进程。

<a id="instances"></a>

## 进程实例（R3b）

1. 从同目录离线包选装 `process.native`（Windows、Linux x86_64）或 `process.docker`（Linux x86_64），再从 **5 管理插件 → 4 启用插件** 启用所需组件。两者需要 Agent 0.5.0 / API 1.4，互不依赖，也都不依赖 `terminal.pty`。调试客户端重新连接节点或点 **刷新能力**。仅在插件就绪后显示相应提供方。
2. 在 **实例 → 新建实例** 保存配置。普通原生进程填节点上的程序、独立参数和可选工作目录；不填工作目录时用节点状态目录。参数按独立值传递，不作 Shell 拼接；需要 Shell 语义时明确选择 Shell。例如 Windows 用 `pwsh.exe`，依次传 `-NoProfile`、`-File`、脚本绝对路径；Linux 用 `/bin/sh`，依次传 `-c` 和命令。不要把 Windows `cmd /c` 的命令尾当作通用参数数组；复杂命令建议放入脚本交给解释器。Windows 的普通模式不使用 ConPTY；显式选 **原生 PTY** 才需要 Windows 10 1809 / Server 2019 或以上。Linux 原生运行需要操作系统支持 pidfd。Docker 从本机已有镜像中选取，启动时不拉取镜像；端口和数据挂载须明确填写。
3. 选择实例后点 **启动**、**停止** 或 **重启**。看到任务已受理只表示已入队，按任务终态和刷新后的实例状态核对实际结果。每次实际启动有新的运行代次；停止和重启只针对确认的原代次。Windows 普通模式的显式停止会终止受管 Job 中的进程树。修改配置只在下次启动生效。删除只用于已确认停止的实例，保留外部游戏目录和 Docker 挂载数据。
4. 对有终端的运行，点 **打开终端**，沿用原生终端的标准/高级模式。关闭页面、离开终端、停止 Agent 与明确停止实例是不同的动作。保留原运行标识和已消费序号；重连不会重发未确认输入。发生输出缺口时界面会显示提示。独立 `terminal.pty` 仍可按原入口使用。

**高级模式。** **查看原始请求**只载入请求，不发送。实例控制走 `PluginService/Invoke`，参数示例：

```json
{"requestId":"instance-demo-1","pluginId":"process.native","action":"instance.start","input":{"instanceId":"从实例列表取得的 ID"}}
```

`instance.stop`、`instance.restart` 还须携带 `runId`；异步回执用 `TaskService/GetTask` 按原任务 ID 或[原提交键](#async-tasks)查询。结果未知时，先查询原任务和实例；提供方支持时可用 `instance.operation` 和原 `taskId` 核对持久业务回执，不以新请求重复执行。终端的高级 Open 使用 `<提供方 ID>:<实例 ID>` 和同一次实际运行的 `runId`。

### 普通进程日志

普通模式默认勾选 **记录进程日志**；修改后只应用到下一次普通运行。不勾选仍会持续排空输出，不新增该运行的落盘记录。选中实例并展开 **运行日志**，按代次读取两路采集时间、来源及实际留存窗口；退出后和 Agent 离线期间已采集的内容也可在原资料仍保留时查看。程序自身写在工作目录中的日志文件不在此视图。PTY 和 Docker 输出走终端。

从安装菜单 **1 查看状态与版本** 找到 `process.native` 的插件配置，默认 `{"instanceLogLimitMiB":6,"nodeLogLimitMiB":512}`。两值接受非负整数，缺省字段用默认值。`0` 只取消对应一级容量限制，不是关闭记录；确认退出后仍按最多 72 小时保留。保存文件后[手动重载](#plugin-configuration)，成功即对当前运行应用。无效配置保留上次有效值；回执丢失时先核对实际效果，不盲目重放。容量清理只影响专用记录区；磁盘故障、来不及记录或无法清理时会标明留存缺口或不可用，程序仍可运行。

<a id="engine-access"></a>

### Engine 权限与回退

- **Linux 首装**：选中 `process.docker` 后，按向导明确启用 Docker，再确认安装。安装器会识别默认 rootful Engine 的 `root:docker` 套接字并自动配置 GSManager Agent 服务；不启用则不授予权限。
- **已安装节点**：用新版入口选 **9 更新运行环境**，无需离线包、不重装。Docker 插件未启用时，先用 **5 → 4** 启用，再选 **9**。决定撤权时，用 **5 → 5** 禁用插件后再选 **9**；全卸也会删除安装器管理的权限。权限变化时会短暂重启原本运行的 Agent，客户端刷新后可用原接入信息继续；原本停止的 Agent 保持停止，配置下次启动生效。无需变更时不重启。Windows 此菜单报告没有适用的宿主变更。
- **授权范围**：rootful Engine 的访问通常等同于宿主管理权限，只在信任此节点管理客户端时确认。安装器只设置 Agent 服务的附加组，不修改 socket 权限、系统组成员、Docker Engine、镜像或容器。没有可核验的标准 socket 时明确报告未授权；rootless 或其他自定义 socket 的权限由管理员管理。通过插件配置 `{"socketPath":"/var/run/docker.sock"}` 选择 Engine，改配置后用 **5 → 2** 重载该插件；若只使用自定义 Engine，不要确认针对默认 Engine 的授权。新版登记包含 Docker 权限时应继续用新版入口管理；如需改用旧入口，先用新版撤权。
- **使用和恢复**：在 **实例 → Docker → 新建实例 → 刷新镜像** 确认节点镜像列表。此入口只列本机已有镜像，不会自动拉取。Engine 失联或身份变化不能作为容器已退出的证据；不要并行从外部对同一受管容器执行停止或重启。

正常热换只替换 Worker；独立原生 Runner 和 Docker Engine 仍持有运行。坏候选或不兼容所有者不应替换现有就绪路由。需要退役时先停掉相关实例并核实状态，再从安装菜单单独卸载；活运行或所有者未确认时不可破坏性退役。Runner 崩溃、Engine 状态被重置或主机重启不同于 Agent 换代，原运行可能已经退出或无法核实；不要按进程名、裸 PID 或容器名重认领。结果长期未知时保留原记录和数据，不手改插件状态，也没有强制判为停止的入口。

若插件卸载提示 **Worker 代次未确认退出**，先从菜单 **2 → 2** 停止 Agent，再回 **5 → 3** 重试单插件卸载，或用 **6 → 3** 全部卸载。Linux 补修构建只在持有节点独占锁时核验已记录的进程与载荷，核验过程不会强停进程。原 Worker 存活、旧版空标记、身份未写完、载荷不符，或系统无法提供同一进程视图时仍保留文件。正常停启不依赖这项历史恢复；同次系统启动中的异常退出核验需要 `pidfd_open`（Linux 5.3 起，且容器或系统策略不得禁用），跨系统重启还需可核对的机器身份。回退旧 Agent 不会自动识别新标记；不要手动删守卫或代次文件。Windows 继续使用原有的本机 NTFS 映像核验，首次进入待卸载后可在 Agent 已停止时再次确认卸载。

<a id="async-tasks"></a>

## 插件异步任务（Agent 0.3.0 / API 1.2）

1. 启用 `demo.echo`，标准模式选 `echo.delayed`，填 `text` 和 `delayMs`；也可从高级模式向 `PluginService/Invoke` 发送：

   ```json
   {"requestId":"demo-01","pluginId":"demo.echo","action":"echo.delayed","input":{"text":"hello","delayMs":3000}}
   ```

2. 能力表的 `asynchronous` 为 `true` 时，返回 `task.taskId`（兼容输出 `output.taskId`）表示**已持久入队，不是业务成功**。在同一节点用 `TaskService/GetTask` 发送 `{"taskId":"…"}` 查询。提交回执丢失时按 `{"submissionKey":{"pluginId":"demo.echo","action":"echo.delayed","requestId":"demo-01"}}` 查；同键同输入返回原任务，不同输入报 `ALREADY_EXISTS`。普通同步 `Invoke` 没有此去重保证。
3. `QUEUED` 可用 `TaskService/CancelTask` 取消。Agent 0.7.0 起，只有声明 `cooperativeCancel` 的动作可请求取消 `RUNNING` 任务；`cancellationRequested=true` 表示正在等执行方确认，不是终态。其他动作领取后仍拒绝取消。`SUCCEEDED` / `FAILED` 是确定结果，`CANCELLED` 表示未派发或执行方确认未提交并已清理，`OUTCOME_UNKNOWN` 时先核对实际情况，不自动重做。断开客户端不会取消已受理任务。

**插件作者：** `gsm_plugin_sdk::serve_with_tasks(plugin_id, version, actions, async_actions, handler, hooks)` 中 `async_actions` 是声明动作的子集。处理器为 `Fn(Call, TaskContext) -> Future<Output = Result<Object, CallError>>`；异步派发时上下文有 `task_id`。通过 `context.tasks.submit(action, request_id, input)`、`get(task_id)`、`cancel(task_id)` 的异步结果操作本插件任务，`echo.submit` 是示例。不要在执行槽里等同插件排队的子任务。需要该协议的插件声明 `agentVersionRequirement` 至少为 `>=0.3.0`；旧同步 SDK 入口不变。不得给任务输入放凭据、大文件，或从 Worker 操作任务数据库。

**节点维护：** 宿主独占节点状态目录内的任务 SQLite。0.3.0 未完成任务上限为 1,024，单份输入/输出上限 256 KiB，同插件同时至多一个任务，全节点至多八个。排队任务等待受理时相同的包摘要；不能自动转交新包，管理员可取消。节点重启后未获确定回执的运行记录为结果未知。目前不自动删除历史/幂等记录，需关注磁盘空间；先停节点再备份。降级前处理或记录未完任务并保留数据库，不要删除数据库触发重跑。

<a id="file-manager"></a>

## 文件管理（R4b）

1. 使用 Agent `0.7.0` / API `1.6` 的同平台离线包，在 **4 安装 / 更新组件** 明确选装 `file.manager` `0.1.0`。Windows 从 **5 → 4** 启用，文件权限与节点当前运行账户一致，可使用安装目录外的绝对路径、其他盘符和正常 UNC。Linux 首装按提示确认一个已存在的宿主目录；已有节点从 **9 更新运行环境 → 文件管理授权** 管理授予、换根和撤销。授权只给文件插件使用，不降低业务文件权限，也不授予 Agent、联网插件或其他 Worker 额外宿主权限。详情见[长期约束](constraints/file-management.md#permissions)。
2. 用调试客户端连接目标节点，刷新能力后进入 **节点 → 文件管理**。Windows 输入实际绝对路径；Linux 路径相对于授权根，例如授权宿主 `/srv/data` 后，客户端 `/` 对应该目录，`/saves/game.zip` 对应授权根内的文件。输入路径打开目录、翻页；在行操作查看属性、编辑 UTF-8 文本、复制、移动、改名或删除。文本保存检查读取时的版本；发现已变更时重读并合并。最后一次核对与原子替换之间仍可能有不受 Agent 协调的宿主写入，文件系统未提供原子的版本条件替换。目录复制、递归删除和归档返回任务 ID；按终态核对结果。同卷移动不转成跨卷复制再删除。递归不沿路径中的链接、重解析点或 Linux 子挂载；不可变、只读、文件系统权限不足按实际错误处理。
3. 可创建 ZIP（默认）、7z、TAR、TAR.GZ；另可解压 TAR.XZ、TAR.BZ2、单文件 GZ 和普通单卷无密码 RAR。RAR4 固实归档及部分旧变体不受支持；不恢复档案所有者或特权位，不允许路径越界和覆盖冲突。新目录整体验证后发布；已有目录中若部分条目已提交后发生失败，请按回执核对已落地范围，不直接重做。
4. **上传 / 下载**从浏览器直接连接节点的 HTTPS 地址，同管理端口，不经调试客户端传文件。需要浏览器信任实际证书、能访问公布地址；gRPC 指纹验证不能替代浏览器信任。安装器 **7 → 2 网络** 可配置受信证书与私钥的绝对路径；Linux 专用 Agent 账户须可读取，别给其他账户或浏览器分享私钥。明文 h2c 不签发票据。上传默认不覆盖，提交后才成功；下载完成表示节点发送完毕，不代表浏览器已写盘。
5. 下载可为单次填写 KiB/s 或 MiB/s 上限。高级模式用 `FileTransferService/CreateTransfer`，`direction` 为 `TRANSFER_DIRECTION_DOWNLOAD`，可选 `maxBytesPerSecond` 为十进制整数字符串，例如 `"1048576"` 是 1 MiB/s；省略或 `"0"` 不限速。上传不能提供此字段。每次单独领取短期票据，不重复使用；速率不会影响其他传输或管理请求。连接断开后先查询 `GetTransferStatus`；Worker 或授权换代后旧票据可能已不可查，`NOT_FOUND` 不等于写入从未发生。无法确定上传是否已提交时先核对原目标，不直接重放。
6. **离线下载**另需明确安装并启用 `network.egress`。填写 HTTP(S) 直链和节点侧目标路径，默认不覆盖，可选 SHA-256。离开网页不会取消。按原任务 ID 查询和取消；若提交回执丢失，按 `file.manager`、`file.offline.download`、原 `requestId` 查回。高级入口是 `PluginService/Invoke` 的 `file.offline.submit`，`input` 字段为 `url`、`path`、可选 `overwrite`、`sha256`。不要将含签名的源 URL 写入日志或共享截图。状态显示取消已请求并不表示已取消；发布已不可撤回时按实情结束，不反删目标。联网提供方不就绪不影响浏览、编辑、归档和浏览器直传。

**维护离线任务。** 已绑定任务时，文件插件会在执行收尾或后续提交的有限扫描中，按原任务终态清除输入记录里的完整 URL。若提交回执无法确认、输入记录未能绑定任务，当前不会自动删除它；先按原提交键对账，不直接重发、手删输入记录或修改任务库。状态目录的备份仍按含凭据数据保护。

**更新与回退。** 开发菜单 **2 → 2 指定插件**可以明确补装；再从 **3 → 4 启用已安装的插件**确认，Linux 需同样授权。已有开发节点保留原插件选择。停写并核对原任务结果后再切换授权或升级；旧代次的票据和排队任务不得在新根执行。回退旧 Agent 前收尾任务、禁用文件插件，Linux 用新版安装入口先撤销专用授权；若目标版本预检仍拒绝不兼容清单，从同一菜单卸载该插件后再重试，不手工覆盖可执行文件。卸载保留业务文件，不手工删除任务库。

### R4b 双平台验收（2026-12-06）

| 平台 | 同目录离线包 | 安装入口 |
| --- | --- | --- |
| Windows x86_64 | [gsm-agent-windows-x86_64.zip](../.gsm-dev/releases/r1-q7d3pN/gsm-agent-windows-x86_64.zip) | [gsm-setup.exe](../.gsm-dev/releases/r1-q7d3pN/gsm-setup.exe) |
| Linux x86_64 | [gsm-agent-linux-x86_64.tar.gz](../.gsm-dev/delivery/r4b-linux-r1-7tWFvM/gsm-agent-linux-x86_64.tar.gz) | [gsm-setup.sh](../.gsm-dev/delivery/r4b-linux-r1-7tWFvM/gsm-setup.sh) |

每个平台的两件文件须放在同一目录，无需手工解压。包内说明为构建时快照，包摘要与实测证据以本页为准。

- **Windows 预验：** 普通账户使用同目录安装器首装 0.7.0 节点并显式启用文件插件，选择独立安装目录和回环端口。预验发现 gRPC `Struct` 分页整数接线错误，修复后只热更 `file.manager`，Agent 启动标识不变。[真实节点驱动](../crates/agent/tests/file_release.rs) 分别验证 `network.egress` 未安装、已装禁用和已启用，覆盖安装根外文件 CRUD、过期编辑版本、四类归档、离线未知长度/截断、等待头及正文中取消后源站断流，另核对既有目标及任务库脱敏。Chrome 验证默认自签未授信时明确提示且目标不存在；信任测试证书后直传上传 4,194,304 字节，SHA-256 `b8acb929a38e1c4f07ea6b0eb9988d3acb2a5336043ee1680e3fdf5a88df8ea4` 与源文件一致。
- **Linux 正式候选：** 在指定机的独立 Ubuntu 24.04/systemd 255 客体，使用[离线包和同目录入口](../.gsm-dev/delivery/r4b-linux-r1-7tWFvM/) 完成首装、存量补装、授权、换根和撤销。包 SHA-256 `58e042c9be2b991926993c60f1b8a0847cfb491fdc9a0be2bf9820ca898ee942`，入口 SHA-256 `e5152e9e0d20f93258d69edc45d63d72b6355ed4338583116c810ce66c61de6b`。核验执行器非 root，`CapEff`、`CapPrm`、`CapBnd` 均为 `0xb`，`NoNewPrivs=1`。从进程的实际根视图确认 `/proc`、`/sys`、`/dev` 为空，授权数据挂载保留 `nosuid,nodev,noexec`。换根和撤销没有重启 Agent，也未修改授权外哨兵。
- **Linux 同批业务与浏览器：** 真实 TLS gRPC 驱动通过文件管理、四种归档往返、离线下载与取消。Chrome 用受信短期测试证书，从 Agent 直连传输 4 MiB；不限速约 0.58 秒，1 MiB/s 约 4.51 秒，两份 SHA-256 与节点源文件一致。并行不限速请求仍正常完成；取消 1 B/s 请求后，原传输以发送 2 B、状态失败结束。上传的回执为节点已提交，并通过同一界面编辑授权后创建的私有文本。
- **Linux 浏览器负例与关页：** 正式候选仍可经指纹验证的管理连接列目录，但默认自签证书不受 Chrome 信任时，独立 HTTPS 正文请求返回 `ERR_CERT_AUTHORITY_INVALID`；只断开正文转发、保留管理连接后返回 `ERR_CONNECTION_REFUSED`。两次都明确提示 HTTPS 文件入口不可用，未降级、未转发正文，也未创建上传目标。另从 Chrome 提交离线下载，在执行中关闭浏览器，确认目标尚未发布后才放行源站正文。重新打开后用高级 `GetTask` 按原 ID 查到 `TASK_STATE_SUCCEEDED`；实际落盘 1,200 B，回执和系统 SHA-256 均为 `655a3ef0465a9f30fddf25f4dde0c19a05c6f9069b83961800c1944165955273`，无暂存残留。
- **Windows 浏览器与开发入口补验：** 同目录候选 `r1-q7d3pN`（ZIP SHA-256 `eceded4d6f164692a7d910b51e6b444c66b613a139d28c18240698a9658b103f`，安装入口 SHA-256 `26271411a5cab944500efa5b77401f18d0448142aae7b84bd0239349cb8a0d99`）更新隔离节点后重跑真实文件驱动。Chrome 流式落盘的 4 MiB 下载不限速约 1.12 秒，设为 1 MiB/s 后约 5.02 秒，两份 SHA-256 均与源文件一致。并行的 1 B/s 下载不拖慢新票据；对低速票据按本次 ID 查询，浏览器取消后节点以已发送 1 B、传输失败结束。另从独立的已有开发节点显式补装文件插件，确认先禁用、后单独启用，原 Agent 启动标识和其他插件选择不变；从开发客户端实际刷新能力并列出安装根外目录。
- **Windows 浏览器文本编辑与地址不可达：** 正式候选用 Chrome 标准表单保存含中文与 emoji 的 UTF-8 文本，界面提示已保存，系统按原字节回读 28 B，SHA-256 `15720ba5c7db9ad4d46aa6b5c8a9e1ce81eab4dc8049c221a4881623722dea10`。公布地址指向隔离的无监听回环端口，浏览器的真实 HTTPS `PUT` 返回 `ERR_CONNECTION_REFUSED`，界面提示文件入口不可用，上传未落盘，管理连接仍可刷新目录。输入 `0.1 KiB/s` 时明确提示无法精确换算，没有发出创建票据或正文请求。此用例未修改 Chrome 证书信任；全卸后回读文件摘要一致，临时接入和监听均已清理。
- **Windows 关页与旧票据退役补验：** 从上述同目录 ZIP 重建节点，用 Chrome 标准表单提交一条 2 MiB 离线下载。源站先写 64 KiB 并等待；在任务执行中关闭浏览器，核对目标尚未发布后才放行剩余正文。重新打开 Chrome 从高级 `GetTask` 按原 ID 查到 `TASK_STATE_SUCCEEDED`、实际写入 2,097,152 B；源站和落盘 SHA-256 均为 `723343d01a50762304fd32787c54af789bee82ba64de055a66eda21bf4e62cc2`。另一条真实 HTTPS 直连以 1 B/s 发送了首字节后热重载文件 Worker，旧流断开、旧票据 GET 返回 HTTP 404，跨代次查旧 ID 返回 `NOT_FOUND`（不视为持久传输终态）。新代次票据完整传回上述 2 MiB，摘要正确、状态完成，Agent 启动标识不变。此处的 HTTPS 探针仅对隔离回环端点跳过证书链验证，不代替前述 Chrome 证书测试。
- **Linux 换根、空间不足与仅解压补验：** 同一正式候选在独立客体内对 4 MiB 的授权 tmpfs 发起覆盖式 12 MiB HTTP 下载，返回 `No space left on device (os error 28)`。原 13 B 目标 SHA-256 `76e39016e06a2ed8d2d8c14adff93369de3cdf9bdb1cbb44743268c5acab37bb` 未变，暂存目录为空，随后目录查询和 20 B 离线下载成功。真实 gRPC 提交 TAR.XZ、TAR.BZ2、单文件 GZ、单卷无密码 RAR4 存储样本四种解压，任务均成功且独立夹具与输出摘要一致；普通压缩 RAR5 的额外复验见下文。真实 HTTPS 流在 1 B/s 发送 1 B 后，从正式菜单 **9 → 2 → 1** 换根，旧流约 1.58 秒提前中断（不是客户端超时），重新 GET 为 HTTP 404，旧 ID 查询 `NOT_FOUND`；新根马上可列出，授权代次变更而 Agent PID 不变。独立客体、源站、挂载和凭据已清理。
- **Windows 排队、冲突与联网换代补验：** 同一正式候选通过新版真实节点驱动：取消排队的离线任务不访问其源站且不生成文件；未同意覆盖的任务遇已有目标失败，旧文件不变、上游断开且无暂存残留。真实 `network.egress` 重载使在途任务以“联网插件连接中断，未发布目标”失败，上游只收到一次请求并观察到断开，原目标未变。新任务随后成功，Agent 启动标识不变。两次补验的正式节点、登记和临时运行均已清理。
- **Windows 旧客户端与 RAR5：** R4a 调试客户端连接正式 0.7.0 节点，真实调用 `demo.echo` 成功。用同一旧客户端以 gRPC 提交普通单卷压缩 RAR5 解压，按原 ID 查询 `TASK_STATE_SUCCEEDED`；唯一输出 `test.bin` 为 1,200 B，SHA-256 `588870a2dade35c2650fbb7898c9a9c7f21fce7c281198604e8d0c9737f2c375`，和独立系统 `tar` 解包一致。
- **Linux 压缩 RAR5、归档冲突与排队取消：** 同一正式候选解压上述 436 B RAR5 样本，唯一输出为 1,200 B，SHA-256 与 Windows 和独立工具一致。解到已有同名目标时明确失败，未发布任何内容，原文件摘要不变、暂存为空。另以首条真实离线任务占住执行槽，第二条按原 ID 查到 `QUEUED` 后取消，直接返回 `CANCELLED`，没有源站请求、目标或暂存。首条任务显式取消后源站看到断开，随后第三条下载成功；本组不是换根中的排队任务测试。
- **Linux 旧离线任务不转投新根：** 让任务 A 等待真实 HTTP 响应头，任务 B 保持 `QUEUED`，从正式同目录入口 **9 → 2 → 1** 换根。A 以联网连接中断失败、源站看到 EOF；B 以授权已变失败，没有发出 HTTP GET。两根均无这两个任务的目标，两根哨兵摘要不变、暂存为空。换根后新提交 C 在新根成功写入 16 B，回执和落盘 SHA-256 一致。授权代次改变，Agent PID 和启动标识保持。隔离客体、源站、凭据与数据均已清理。
- **自动化：** Windows `cargo test --workspace --locked --offline`、Go 联网插件离线测试、8 项浏览器协议与下载兼容测试、同端口 HTTPS 与管理 gRPC、拒绝 h2c 直传、Protobuf 向后兼容检查均通过。
- **Linux 开发入口复验：** 在全新 Ubuntu 24.04/systemd 隔离客体以普通用户应用框架并启动新节点。通过 **2 → 2 指定插件** 补装 `file.manager`，确认先禁用；从 **3 → 4** 通过真实 `sudo` 授权并启用，真实 gRPC 文件管理、归档与缺少联网插件的场景通过。随后 **3 → 5** 撤权，执行器和 socket 停止，文件操作明确返回未启用，原接入信息仍可连接，业务数据不变；全过程节点身份、Agent PID 与启动标识保持。此前未完成的菜单输入不是产品超时。本轮开发节点、工具链及隔离客体均已清理。
- **Windows 权限与有序回退：** 同目录入口对仍启用 `file.manager` 的节点尝试只装 0.6.0，离线预检以 `file.manager` 需要 `>=0.7.0` 拒绝；Agent PID、启动标识、插件代次和文件摘要未变。禁用并卸载文件插件后，按正常入口完成 `0.7.0 → 0.6.0 → 0.7.0`，保留节点身份、原任务、接入和业务文件。旧版 `demo.echo` 跨升级实测可用，升回后只补装并启用文件插件不重启 Agent 或回显 Worker。测试专用 NTFS 子目录的 ACL 拒绝了文件创建（Windows `os error 5`），没有目标或暂存残留；同父可写目录正常创建。测试 ACL 已恢复。
- **归档与授权边界：** 正式 Windows 节点的 ZIP 父目录条目解压任务明确拒绝，目标未发布，目标旁的测试哨兵摘要不变，无暂存。正式 Linux 节点拒绝授权树内指向外部哨兵的符号链接及真实子 bind mount；挂载内容和被遮蔽的底层内容都不可读，同级普通目录正常列出并读回文本。两个哨兵摘要不变，暂存为空。Linux 父目录归档条目另有共用校验器的局部回归，本轮正式包实测该负例的平台为 Windows。
- **验证边界：** 真实文件系统空间不足在 Linux 隔离卷实测；Windows 未单独制造磁盘耗尽。发布边缘与结果未知有局部状态机回归，本轮未在正式节点强制丢失原子发布回执。两套离线包未公开发布。
- **清理：** Windows 通过同一菜单全卸，重试清理已退出的历史 Worker 代次后安装登记恢复到测试前状态；已清理本轮浏览器、客户端、回环转发、临时目录和两份测试 CA。Linux 正式节点已全卸，独立容器、测试 CA/私钥、诊断探针及临时构建目录已清理；宿主在役服务仍为 `active`，PID 与单元摘要未变。

<a id="file-plugin-sdk"></a>

### 供其他插件使用的文件能力（R4c）

`file.manager` `0.2.0` 在 Agent `0.7.0` / API `1.6` 上额外提供内部 `file.manager.fs` v1。用同目录入口 **4 安装 / 更新组件** 只选 `file.manager`，按原方式启用；升级保留启用状态及 Linux 文件授权。它仍是可选插件，不影响没有文件依赖的 Worker。原有文件管理页面、公开 gRPC 和浏览器 HTTPS 直传不变。

- 在 Rust 消费插件中依赖 [`gsm-file-sdk`](../crates/file-sdk/Cargo.toml)，用 `Hooks::with_bridge_imports(vec![gsm_file_sdk::import()])` 声明契约。只有整个插件都依赖文件管理时才在清单声明对 `file.manager` 的版本依赖（首个支持该契约的版本是 `0.2.0`）；否则只在需要文件的动作处理 `missing`、`disabled`、`notReady`、`incompatible` 等错误，不用 Shell 或本机文件 API 绕过。
- 用 `FileClient::new(context.bridge.clone())` 查询授权代次、分页列目录、读元数据、建目录、移动或删除单项。Linux 路径按授权根解释，Windows 用实际绝对路径。Windows OS 拒绝、Linux 越界及版本冲突按实际原因返回。该 SDK 用于代用户操作节点宿主文件，不用于插件自己的日志和状态，不直接访问 Linux 文件执行器。
- 在提交时绑定 `generation`；递归删除还需由消费方确认并绑定 `stat` 返回的 `identity`。在已领取的持久任务内调用 `FileClient::for_task(&context)`，再执行复制、递归删除或流式读写。`next_chunk()` 读到成功关闭才确认读取完整；`write_chunk` 每块最多 64 KiB，写入必须显式 `commit()` 或 `abort()`。默认选 `CreateNew`；只有明确允许覆盖时用 `Replace` 或 `IfRevision`。暂停供数时可监听 `FileWriter::interrupted()`，可参考[独立验收 Worker](../tools/file-probe/src/transfer.rs)。
- 请求取消不等于已取消：已确认中止且未发布后再确认取消；递归删除若已删一部分会报告已删除的数量，不宣称回滚。文件 Worker 换代、授权变动或提交回执丢失时，先按原任务 ID 和目标核对，不自动重放。回退至 `file.manager` `0.1.0` 后，旧公开操作可继续用，新消费端会明确报告契约不兼容。

真实节点验证可使用[隔离验收测试](../crates/agent/tests/file_bridge.rs)，它通过 TLS `Invoke` 和 `TaskService` 调用独立 Worker，并核对宿主文件。验收探针不在默认发行清单中。涉及重载的用例只运行在核对了节点标识的独立节点上；同一验收目录的用例应串行运行（`--test-threads=1`）。

- **Windows 正式更新包：** [ZIP](../.gsm-dev/delivery/r4c-windows/gsm-agent-windows-x86_64.zip) 与 [安装入口](../.gsm-dev/delivery/r4c-windows/gsm-setup.exe) 放在同一目录。ZIP SHA-256 `fcc1086f10531ffbbeade77db7dae40729d90986d508fa262474653ebb9c1054`，入口 SHA-256 `3866e0ab21249f01aa86364f7f229202caf6be21e8328ba51c67956136c48a93`。正式入口首装隔离 Agent 后按需补装，缺失、禁用、回退旧版不兼容及恢复后就绪均通过；旧版的公开列目录仍可用。最终单插件包从正式入口热更后，真实文件操作和在途重载用例均通过（2/2）。写入 2 MiB + 17 B 的宿主摘要与读回一致，冲突和取消未覆盖原内容；重载时原任务状态为 `OUTCOME_UNKNOWN`，未发布目标或留下暂存，独立消费者和 Agent 未重启，新任务正常。正式测试节点从同一入口卸载，测试端口和安装登记已恢复。
- **Linux 正式更新包：** [TAR.GZ](../.gsm-dev/delivery/r4c-linux/gsm-agent-linux-x86_64.tar.gz) 与 [安装入口](../.gsm-dev/delivery/r4c-linux/gsm-setup.sh) 放在同一目录。包 SHA-256 `5626821ef32eee4e6234a1bf390d64263aef0ae73727135076c622c781314cc6`，入口 SHA-256 `b679a281979af7d8aea74af12932007540a721333133043ea70c03ae3e3bad45`。指定测试机的隔离 Ubuntu 24.04/systemd 客体从同目录入口首装 Agent `0.7.0`、补装文件插件并完成实际授权。初轮缺失、禁用各 1/1；最终单插件包正常读写及在途取消 1/1、在途重载 1/1。授权根外链接被拒绝，旧写流未发布也无暂存，独立消费者继续运行，新写入成功。测试容器、授权和远端临时目录已清理。
- **Windows 开发入口：** 在独立工作区用开发菜单 **2 → 2** 补装两个插件，确认初始禁用；用 **3 → 4** 分别启用，再启动开发 Agent 和调试客户端。真实 TLS 文件桥接和在途重载通过（2/2），过程未改变该次 Agent 启动标识。通过开发菜单停止，测试目录已清理，原开发节点仍在运行。
- **验证边界：** Linux 开发菜单、主动换根及 R4b 旧包回退尚未在本轮复验；Windows、Linux 的在途重载发生在提交前，未强制丢失原子发布完成后的回执。Windows 工作区 `cargo test --workspace --locked --offline` 已通过。原浏览器入口未修改，本轮不重新签收 R4b 浏览器矩阵。

<a id="network-egress"></a>

## 插件出站联网与传输 SDK（R4a）

`network.egress` 是节点内部的可选 Go Worker，供其他插件发送网络请求，不是公开代理，也不是浏览器直传文件入口。目标为 Windows、Linux x86_64；需要 Agent `0.6.0` 或兼容版本。已提供通过双平台验收的[离线候选包](#network-egress-verification)，尚未公开发布。

1. 将同平台离线包和同版本安装入口放在一起，在 **4 安装 / 更新组件** 明确选中 `network.egress`。首装回车不选它；已装的其他组件不需要重选。装好后用 **5 管理插件 → 4 启用插件**。确认就绪后，从使用它的业务插件执行对应功能；没有单独的联网调试代理菜单。
2. 开发节点可用 **2 编译打包 → 2 指定插件** 明确选它并应用补装，再用 **3 高级设置与会话管理 → 4 启用已安装的插件**。构建者需要满足模块的最低 Go 版本；运行节点不用安装 Go。构建仅框架不需要 Go。
3. 普通短请求支持 HTTP/1.1 和 HTTPS 自动协商 HTTP/2；可显式指定 HTTP/2、明文 h2c（prior knowledge）或 HTTP/3。`ws/wss` 使用 RFC 6455 握手；也能以 HTTP 流订阅 SSE。WebSocket 不等同于 HTTP/2 或 HTTP/3 的扩展 CONNECT。不关闭 TLS 校验，不把失败静默降级为明文或其他协议。
4. 既有 `TaskService/GetTask` 返回运行中的可选进度：已传文件字节、实测速率和已知总量。总量未知时只显示字节/速率而非百分比，任务仍可正常完成。进度快照不跨节点重启；终态仍持久。上传报告远端确定的 HTTP 结果，不代表对端应用已持久化到磁盘。结果未知时先查询原任务或核实目标，不自动再传。
5. 正常禁用或换代会断开旧网络流，不影响无依赖的插件。回退旧 Agent 前，先收尾在途任务、禁用依赖方及联网提供方，再用匹配的同目录安装入口应用旧包；保留任务库、配置及用户文件。旧安装入口不读取 v2 包。

### 给插件作者

通过 `gsm_network_sdk::import()` 声明 `gsm.network` v1，在 `serve_with_tasks` 的 `Hooks::default().with_bridge_imports(vec![gsm_network_sdk::import()])` 中注册；随后用本次 `TaskContext` 建立 `NetworkClient`。只在整个插件确实离不开它时声明硬依赖 `network.egress`；否则处理未安装、已禁用、未就绪或不兼容报错，不能悄悄直连。配置、请求和回执的授权由消费插件定义，不将 SDK 本身变成远程可调用的通用代理。

```rust
use gsm_network_sdk::{DownloadOptions, NetworkClient, RequestOptions, UploadOptions};
use std::num::NonZeroU64;

// 在框架已领取的任务处理器中；URL、源文件和目标由具体业务生成。
let network = NetworkClient::new(&context);
let request = RequestOptions::new(download_url, "example-plugin/1.0");
let mut download = DownloadOptions::new(request, destination);
download.max_bytes_per_second = NonZeroU64::new(1_048_576); // 本次下载 1 MiB/s
let downloaded = network.download(download, |_| {}).await?;

let request = RequestOptions::new(upload_url, "example-plugin/1.0");
let mut upload = UploadOptions::new(request, source);
upload.max_bytes_per_second = NonZeroU64::new(524_288); // 本次上传 512 KiB/s
let uploaded = network.upload(upload, |_| {}).await?;
```

默认 `None` 不限速；选项是本次文件正文的上限，不含 HTTP/TLS 或 multipart 边界，其他调用不受影响。外部配置如用数字接受上限，只允许正整数，缺字段才表示不限速。默认下载不覆盖，设置 `overwrite` 才允许替换；可用 `sha256` 比对。上传默认原始 `PUT`，也可选 `POST` 和 `Multipart`。回调可直接读取 `TaskProgress`，SDK 会尝试同时报告给已领取任务；业务回执只保存必要的非敏感字段。节点令牌、服务凭据、签名 URL 和原始正文不要写进任务输入、回执、日志或调试历史。

短请求用 `request`，最长 5 秒、请求与响应缓冲各最多 1 MiB；大正文用 `request_stream`，同时收发以免对端提前回复时相互等待；无正文也应显式 `finish()`，提前丢弃未完成的流会取消。下载会创建新的私有文件；Linux 通常使用 `0600`，不复制旧 inode、属主或 ACL。Windows 覆盖时核对原所有者与 DACL，不复制 SACL；文件系统不能等效应用访问控制，或发现目标已变化时，明确失败。最后一次核对与提交不是文件系统条件写入，目录仍应由可信进程管理。`connect_ws` 提供双向消息，`subscribe_sse` 提供流式字节（调用插件按实际 SSE 事件格式解析）。实际响应状态应交由业务处理，不把 HTTP 错误状态当 gRPC 成功业务结果。

<a id="manual-cli"></a>

## 排查用：手工 CLI 和日志

正常安装用首页的同目录入口，不要为首次安装手工解压。仅在排查旧 R1 发行包或明确需要独立 CLI 时，从可用的载荷目录操作。下面是 Linux 示例；Windows 将 `gsm-agent`、`gsm-dev-client` 换成对应的 `.exe`。`--state` 必须是本账户可保护的专用目录，不和正式服务共用。

```text
./bin/gsm-agent --state ./node serve --listen 127.0.0.1:0
./bin/gsm-agent --state ./node health
./bin/gsm-agent --state ./node plugin apply --package ./plugins/demo.echo
./bin/gsm-dev-client --state ./node
./bin/gsm-agent --state ./node stop
```

第一条保持前台，在另一个终端操作；客户端同理。新版默认禁用的示例需先从插件管理中启用。CLI 的 `plugin apply --package <目录>` 接收包含 `plugin.json` 和 Worker 的目录；`plugin status` 看包与代次，`plugin reload --id demo.echo` 重载，`plugin rollback --id demo.echo` 回上一已知包，`plugin uninstall --id demo.echo` 卸载。不覆盖运行中的可执行文件。候选未就绪不切走旧版，停机时应用只改变下次启动选择。自编 Worker 的包目录应从可执行文件位置取得，不依赖初始工作目录；长路径场景宿主可通过 `GSM_WORKER_DIRECTORY` 提供真实目录。

`serve` 的 `--listen` 和 `--advertise` 分别控制监听和公布地址，`--tls-cert`、`--tls-key` 可指定自管证书。确需明文才加 `--plaintext` 并公布 `http://`，不混用证书选项。`connection-info` 用于**显式导出秘密**，直接写到私有位置。运行日志按节点本地日期归档，正式默认 `INFO`、保留 30 个日历日；`--log-dir`、`--log-level`、`--log-retention-days` 可调整。开发终端支持级别着色，`NO_COLOR=1` 可关闭；归档和重定向保持纯文本。客户端用 `--state` 时写节点的 `logs`，用 `--connection-info` 时写当前目录的 `logs`，独立模式写当前账户客户端状态目录。

<a id="development-menu"></a>

## 开发者：从源码运行、编译和恢复

准备 Rust/Cargo 和对应平台链接器；主仓检出先初始化子模块。从主仓或 Agent 仓运行 `pwsh -File dev.ps1` / `sh dev.sh`，两级菜单使用同一个工作区的开发状态 `.gsm-dev`，不操作正式安装，也不启动 Panel。

Windows 若在很深的源码目录遇到 MSVC `LNK1181`，先用较短的独立源码路径重试。此项针对开发构建；不需要为已构建的正式离线包安装 MSVC。

- `1`：启动 Agent，等真实节点就绪后启动/打开调试客户端并跟随日志。只有客户端每次按当前源码增量构建；未变化复用，变化只换客户端并保留网页端口，不自动升级 Agent 或插件。Ctrl+C 离开日志视图，不会停会话。
- `2`：选择全部、指定插件或仅框架。每次成功输出一个当前平台的离线包和旁边的安装入口，核对组件和摘要后再决定是否应用到**开发环境**。拒绝也保留包，选定更新保留已有启用选择；没启动的 Agent 不因为应用更新而启动。可以开第二个终端操作。
- `3`：查看实际状态、附着日志或停止本工作区的会话。首次开发会话中的两个示例默认禁用。
- **已有开发节点补装**：用 `2 → 2 指定插件` 选中 `process.native` 或本平台可用的 `process.docker`，确认应用；补装保持禁用。再用 `3 → 4 启用已安装的插件` 单独启用，在当前客户端刷新能力并尝试实际操作。构建范围“全部”会把插件放进离线包，不替既有节点默认追加新插件。Linux 开发 Runner 直接独立启动，正式 Runner 用同低权限账户的独立 systemd 单元；正式停启不能由开发测试替代。
- **误删开发载荷**：保留 `.gsm-dev`，先核实原节点是否在运行；已停时选 `1` 可重新构建并选用缺失的 Agent/客户端，保留身份、配置和插件。也可选 `2 → 全部/仅框架` 打包并确认应用。只打包插件不会修复丢失的框架；权限错误、类型错误及摘要不符不是丢失。只删压缩包不影响开发启动。

<a id="verification"></a>

## 已验证的范围

<a id="network-egress-verification"></a>

### R4a 出站联网候选（2026-12-06）

Agent `0.6.0` / API `1.5`，`network.egress` `0.1.0`，同目录离线包使用清单 v2，Worker IPC 仍为 v1。包内使用说明是构建时的本页快照，整包摘要与构建后的验收记录以本页为准。候选未推送或对外部署。

| 平台 | 压缩包 SHA-256 | 同目录入口 SHA-256 |
| --- | --- | --- |
| [Windows x86_64](../target/delivery/r4a-20261206/windows/) | `4aabd0cd884774ce17f6644d29cf9aa14dfa180971338a44660517f5858b89ea` | `e4520e848d6598c9a5ac03ae532ef8d65f2f60ef89179134d4fb4c34017aff55` |
| [Linux x86_64](../target/delivery/r4a-20261206/linux/) | `3efaa7e2c47df70045286528b5f60817dddaf5dc90450b3aa04a542aec09f3f2` | `0f83be231111f50c8e43126614cace7e1ec301304a244d9b8adc6d5b430646e4` |

- **复现方式。** 从上表同目录入口启用 TLS 节点，首装回车确认联网插件不出现，再按 **4 → 选 `network.egress`** 补装并按 **5 → 4** 启用。构建 [独立验收探针](../tools/network-probe/Cargo.toml)，在隔离节点本机配置其回环夹具与数据目录；该探针不在发行包中。标准模式提交 `probe.download`（`scenario=unknown`，`maxBytesPerSecond=131072`）和 `probe.upload`（`scenario=ok`，相同上限）。高级模式用 `GetTask` 查询原任务 ID，检查 `bytesTransferred`、`bytesPerSecond`、适用时 `totalBytes` 和终态；不重发 `Invoke`。有限的 512 KiB 样本、服务端摘要和存盘回读一致才算通过。开发入口用 **2 → 2** 补装并 **3 → 4** 启用，使用同一载荷与正常 SDK 接线。
- **Windows 最终包。** 在当前账户专用隔离目录通过正式入口默认首装、明确补装、启用和同包重载。坏 Worker 的握手被拒，原联网代次 `3` 与回显代次 `2` 保持。安装后调试客户端真实下载/上传 `524288` 字节，设定 `131072 B/s` 时分别用时 `4037`、`4026 ms`，摘要一致；未知长度时总量缺省。不限速对照下载用时 `46 ms`。夹具收完上传正文但丢回执时，原任务为 `OUTCOME_UNKNOWN`。开发菜单补装启用后，以同一构建和开发状态启动隔离节点，探针返回 HTTP/1.1 `200`、`18` 字节。
- **Linux 最终包。** 在约定测试机的隔离 Ubuntu 24.04/systemd 容器以同目录入口首装、补装保持禁用、启用；用已安装调试客户端的本机 API 发送真实 `Invoke` 和 `GetTask`。同样限速的 `524288` 字节下载/上传耗时 `4004`、`4006 ms`，各有 14 个进度样本并与对端摘要一致。热重载联网代次 `1 → 5`，Agent 启动标识、回显和探针代次不变；损坏档案副本的 SHA-256 校验失败，旧路由仍能请求。单插件卸载、全卸载均通过且外部哨兵保留。通过 `dev.sh` 菜单启动同一版开发节点并拿到真实 HTTP/1.1 `200`。未重复 Linux 浏览器表单点击；Linux 客户端通过实际安装后二进制调用，浏览器标准/高级模式的实点在 Windows 完成。
- **Windows 局部回归。** Agent、插件 SDK、网络 SDK、探针、节点协议、安装器与发行器 104 项通过，4 项已有手工/子进程用例按约定忽略；最终修改再跑退役拒绝和契约冲突 3 项。用真实 ACL 与共享锁检查 Windows 原数据及权限保留。调试浏览器曾实点标准表单，随后高级模式查询同一任务，返回 `SUCCEEDED` 和真实文件摘要。
- **协议测试。** Windows、Linux 原生 Go 回环验证 HTTP/1.1、TLS HTTP/2、h2c、HTTP/3、SSE、WS/WSS、multipart、限速等待取消及不重放；Linux 同时通过 Go 竞态检测。使用本机 TLS 夹具和业务探针，未访问真实第三方服务，也不宣称覆盖所有第三方的 HTTP 扩展、代理服务或浏览器直传。
- **清理。** Windows 最终包单插件卸载及全卸载通过，测试监听、登记、进程和隔离目录已清理；Linux 全卸后移除本轮独立容器与测试目录，宿主原 Agent 仍为 `active`（PID `220442`）。仅保留上表四份发行文件，不附测试凭据或节点状态。

<a id="process-verification"></a>

### R3b 进程实例候选（2026-12-06）

Agent `0.5.0` / API `1.4`、`process.native` `0.2.0`、Linux `process.docker` `0.1.0`。以下是包含 Worker 退役补修、实际跑过双平台正式入口和卸载回归的同目录离线候选，未推送或公开发布。Linux 副本与指定测试机上实测产物的两个摘要逐一一致。包内使用说明是构建时的本页快照，构建后的实测证据和整包摘要以此页为准。

| 候选 | 压缩包 SHA-256 | 同目录入口 SHA-256 |
| --- | --- | --- |
| [Windows x86_64](../.gsm-dev/releases/r1-0h4jNQ/) | `3c009d2fa7f84805dfd1c899e394e5e1555023e5f050988e12880dacdb9b53dd` | `67a3884f23f449971f3cad37c305019e877c01a20ca118d5406c34aa37be107e` |
| [Linux x86_64](../.gsm-dev/delivery/r3b-linux-retirement/) | `783f26e4df2ff9aba4c2b3d40be8cee527bd62caf8e578b7268072c0fc2430bd` | `fa140883d6e9fe6cb4d20c56c791d0cd1ee9daceb9835205ee7f469c0ed10263` |

- **正式安装与普通进程。** Windows 11 构建 26300 的独立目录、Linux `192.168.10.66` 的隔离 Ubuntu 24.04/systemd 客体，均从上表的正式入口首装走 TLS，选装 `process.native` 而不装 `terminal.pty`。两端的[真实进程驱动](../crates/agent/tests/process_release.rs)通过字面参数、外部工作目录、缺失程序、并发幂等提交、旧代次拒绝、自然退出 `23`、显式停止进程树、无关实例存活和两路日志开关。较早的候选也在两端实测：正常停启、强停 Agent、强停 Worker 后重新启用、仅更新 Agent，原 PID、启动时间和运行代次保持，子进程心跳推进。Windows 在活运行时用正常菜单退到上一兼容插件构建再升回，Worker `1 → 2 → 3`，Agent 和原 PID、启动时间、运行代次保持。Windows 正式节点从普通桌面启动；继承不允许脱离的测试 Job 时会明确拒绝 Runner 启动。
- **终端与浏览器。** 两端的[原生 PTY 实例驱动](../crates/agent/tests/process_terminals_release.rs)核对初始 `86×27`、真实输入/缩放、输出缺口、旧运行保护和明确退出。Worker 强停、Agent 正常重启及 Agent 强停后，原 PTY 实例及内存标记保持，终端游标 Windows `24 → 36 → 67`、Linux `27 → 35 → 45`。两端使用上表包实际安装的客户端，在浏览器标准表单保存、启动并删除普通实例，高级模式 `GetTask` 均返回原任务 `TASK_STATE_SUCCEEDED`；Windows 页面还读回实际 stdout。较早的同轮候选实测了旧独立 `terminal.pty` 会话跨 Agent 与插件升级；也实测了 Linux 浏览器从本地镜像列表创建 Docker 实例、高级终端帧读回内存标记及实际 `92×29`，并从标准界面停止、删除。Windows 候选 PE 未静态导入 ConPTY，未在更早的 Windows 真机复测。
- **真实 Docker。** 客体内独立 Docker Engine，没有挂载宿主 Docker 套接字。新包在未安装 `terminal.pty` 时验证实际端口字节回显、挂载读写与删除后保留、主进程终端输入/缩放、输出缺口、停止及同一容器再次启动后的新代次。精确强停 Worker、Agent 正常重启和 Agent 强停均接回原 `run_id`、同一容器及启动身份，Worker `3 → 4 → 5 → 7`，终端游标 `15 → 21 → 26`。完整 Engine 错误回执与回执截断/丢失的区别有 Unix socket 夹具回归，没有对真实 Engine 注入断线故障。
- **日志与配置。** 两端默认 `6 / 512` MiB、运行中 `0 / 0` 可超过 1 MiB、调低对应一级上限后保留运行代次。Windows 在线回收后的节点占用为 `1,044,931` 字节，PID 未变化，溢出配置被拒后实际策略不变。Linux 单实例按文件计为 `1,043,347` 字节，负数配置保留旧策略，缺字段回退默认。缓冲饱和、写入失败、临时占用后重试、两级配额独立和 72 小时回收以可控条件的单测覆盖，未把测试时钟当正式经过时间。
- **开发与自动化。** 两个平台用原开发菜单启动 `076ba8a`，按 `2 → 2` 补装保持禁用，按 `3 → 4` 单独启用，原插件选择和 Agent 启动标识保持。另建新开发节点，Windows 普通进程和 PTY、Linux 普通进程、PTY 和私有 Engine Docker 均实跑通过。开发 Linux 直接启动与正式低权限账号的独立 systemd Runner 分别验证。Windows 全工作区 171 项通过、7 项夹具按设计忽略；Linux 185 项通过、5 项夹具按设计忽略，专用驱动另行实跑。Linux 回归确认活 Worker、旧空标记、节点或载荷不符均拒绝，PID 复用与观察失败分别判断，实际启动接线会生成结构化标记。跨系统重启判断只做了局部测试，未重启指定宿主。
- **强停后的正式退役。** 旧 Linux 候选因空的历史 Worker 标记失败（例如 `process.docker` 代次 `5`）。新包用 `systemctl kill --signal=SIGKILL --kill-whom=main gsm-agent.service` 强停隔离客体的 Agent，再经正式菜单启动，回到原 Docker 运行。待真实停止并删除、确认两插件实例列表和私有 Engine 容器列表为空后，经 **6 → 3** 一次全卸，移除了历史代次、Worker 载荷及 Agent / Runner 的 systemd 登记，挂载文件和外部工作目录保留。随后独立的 PTY 强停场景也全卸通过。Windows 强停后的首次全卸报告代次待卸载；Agent 已停时从同一菜单重试，通过原有 NTFS 核验并保留外部数据。
- **故障、回退与并行。** 两端用正常离线菜单提交会在握手阶段失败的 `process.native` 候选，原就绪路由、PID、启动时间及运行代次保持，仍可查询。Linux 另用 Runner 协议不兼容的候选验证同样拒绝；兼容构建热换并回退到原包后，接回同一 PTY 和内存标记。两端均实测活实例阻止卸载、普通与 PTY 并行且停止普通实例不影响原 PTY、显式 Shell 写入安装外目录及操作系统执行权限拒绝。Windows 的显式 Shell 通过 PowerShell `-File` 验证；`cmd /c` 单字符串示例未作为通过用例。
- **验证边界。** 旧独立终端跨版本、仅更新 Agent 时的普通进程连续性、Docker 浏览器专属表单及高级终端帧、长时间运行的配额变更使用本轮较早的候选证据，未把它们当作上表包的逐项重跑。Windows 早期系统、真实主机重启、真实 Engine 回执丢失和真实磁盘占满未实测；相应可控分支见局部回归。引入新格式之前已留下的 Linux 空 Worker 标记不会自动恢复。
- **清理。** Windows 按菜单全卸，隔离开发会话、测试进程、监听、安装与工作目录均已清理。Linux 先完成正式全卸，再移除隔离客体、私有 Engine、挂载、转发和临时工作区；原宿主 Agent 为 `active`、PID `46029`，单元摘要仍为 `645a343fc714e794c9268d750a6310803112dca71b23ecbdae353fc6a1f08f1b`。Windows 原开发进程和 Linux 原 R3a 测试客体未变。删除客体没有计入产品卸载验收。

### 更新运行环境验收（2026-12-06）

- Linux x86_64：在 `192.168.10.66` 的独立 Ubuntu 24.04/systemd 客体运行新版安装入口，使用独立 Docker Engine 29.9，不挂载宿主 socket。先用旧安装入口、兼容离线载荷建立未授权的节点，确认真实客户端 `image.list` 返回 `Permission denied`。使用新版入口且不放离线包，测试取消不重启、授权后读到 `busybox:1.37.0`、重复更新不重启、停机状态更新不启动、禁用后撤权、全卸清理。运行时更新保留原接入信息，既有测试容器 ID、PID、启动时间及 socket 的 inode、属主和权限不变。用新入口及同目录包另测首装，确认自动授权后真实镜像列表可读，并完成全卸。
- Windows x86_64：从正式离线入口在受保护的独立目录默认首装，执行 **9** 返回无适用变更，前后 Agent 启动标识相同；按菜单全卸，核对目录、测试进程及登记已清理。
- 安装器局部自动化：Linux 23 项通过；Windows 15 项通过、1 项子进程夹具按设计忽略。构建使用原开发菜单，未把发行组权限注入开发节点；开发启动继承当前 OS 账户，真实 systemd 权限以上述正式流程为准。未做系统崩溃和真实 daemon-reload 故障注入；不声称覆盖自定义 Engine 授权。候选未公开发布。

### 其他历史验收

- **Windows 安装器管理员警告（2026-12-06，候选，未发布）。** 用新的 [Windows 安装入口](../.gsm-dev/releases/r1-2FANIS/gsm-setup.exe) 和同目录仅框架包在本机非提权会话首装；未出现管理员警告，真实 HTTPS gRPC 健康、重新打开菜单、停启及全卸通过。Windows 安装器测试 14 项通过、1 项子进程夹具按设计忽略，含系统转换内置 Administrator 的 SID 和拒绝其他账户变更 ACL 的用例。Linux 用当前源码构建的同目录入口和仅框架包在 `192.168.10.66` 的独立 systemd 容器复测同样流程，原宿主服务保持运行。开发菜单构建了离线候选，未应用到既有开发节点。测试进程、登记及隔离安装已清理；**实际 Windows Server 提权会话仍待验收**。
- R1 的节点、插件和客户端，以及 R2 的同目录安装管理和后续 0.2.0 插件管理，有各自版本的 Windows/Linux x86_64 发行验收记录；不要用旧包的结果或摘要证明新版本通过。
- **0.3.0 异步任务已实现，尚未完成双平台发行验收。** Windows 从安装入口验证了排队、查询、取消、Worker 强停及 Agent 正常重启，未覆盖热重载/异常退出专项。Linux 做了真实包载荷的任务联调、同包热重载和 Agent 异常重启，未从 Linux 正式安装入口验证；两端未做这轮的浏览器点击，双异步插件并行未覆盖。本段来自既有验收，不是 PTY 测试。

<a id="plugin-config-verification"></a>

### 插件配置与手动重载验收（2026-12-06）

Agent `0.5.0` / API `1.4` 与 `demo.identity` `0.2.0` 通过 Windows、Linux x86_64 离线包验收。测试使用各平台的同目录安装入口和下表所列离线包，节点走默认 TLS。Linux 使用指定测试机上的隔离 systemd 容器，Windows 使用本机隔离状态目录和回环端口。交付采用同一批已验收文件，四项 SHA-256 均已复核。

| 平台 | 离线包 SHA-256 | 安装入口 SHA-256 |
| --- | --- | --- |
| [Windows x86_64 候选](../.gsm-dev/releases/r1-7lJcjH/) | `f8001ad576f0806fbf4ba046d27dad5cca3a58a4c654d1adee823db800d67313` | `dde1bed0564d8f18602fcb90b4cb8fb217c43d2ddabcd03f4e0a1aae7e62c75f` |
| [Linux x86_64 候选](../.gsm-dev/delivery/plugin-config-linux-preview/) | `85ef7548a23ab79bb0f620da16c6857f67d5cb9c3cacbd6acfff188f11e0d3e6` | `b887a95014661d7a1a5d78232d8cc42d587c610acbf3e3046fd520959dc28bdf` |

- **配置与回执：** 两端实际用安装菜单和网页标准模式原位重载 `demo.identity`。保存文件但不重载时仍读到旧值；重载后标签改变，`workerId`、Worker 代次和 Agent 启动标识保持。网页高级模式对坏 JSON 实发 `ReloadPlugin`，两端均返回 `applied=false` 和 JSON 位置，仍读到上一份有效配置。未声明配置的旧版 `demo.echo` 在菜单重载后换代，未生成配置文件。两端新版包均完成隔离首装和全卸。
- **旧 PTY：** 从 [R3a 已验收离线包](#pty-handoff)安装 `terminal.pty`，只升级 Agent `0.4.0 → 0.5.0`，插件摘要不变；再从新版菜单重载旧 Worker。Windows 代次 `6 → 8 → 9`，在原 `RunRef` 读回探针内存标记、递增计数与 `92×32` 实际尺寸。Linux 代次 `1 → 2 → 3`，原 Runner、子进程标识及内存标记保留，实测 `92×32`、`94×29`。Linux 另以相同原会话完成仅 Agent 回退到 `0.4.0` 再升回 `0.5.0`。Windows 的框架回退及再次升级以隔离节点停止状态核对。配置在两端单插件与整套卸载后摘要不变；Linux 还验证重新启用同一插件能读回卸载前的值。
- **开发与自动化：** 两端通过开发菜单构建、应用并启动 `0.4.0` 节点，再在同一独立工作区在线更新至 `0.5.0`，保留原有插件选择；Linux 另外核对已启用的回显插件仍为启用。随后两端在开发节点启用示例并原位重载，未换 Worker。Windows 全工作区测试 143 项通过、4 项夹具按设计忽略；PTY 续接夹具另行实跑通过。Linux 全工作区测试 138 项通过、2 项夹具按设计忽略。
- **清理：** Windows 测试目录、进程、端口和安装登记均已移除，原开发会话保持运行。Linux 探针经真实停止任务退出，安装菜单全卸后回查程序、凭据、监听和 systemd 登记均已移除；本轮容器、网页中继和构建临时目录已清理，宿主正式 Agent 与旧测试容器不变。两端只保留候选产物；未公开发布。

<a id="pty-handoff"></a>

### R3a 双平台离线包验收（2026-12-06）

两套 x86_64 候选包通过原生 PTY 离线验收。Agent 为 0.4.0 / API 1.3，`terminal.pty` 为 0.1.0。实现收录于 Agent 提交 `499a1fb`，开发起点为 `63554e7`。实测结果适用于下表所列摘要对应的包和测试环境。

**Linux 的测试环境**由 Docker 提供独立的 Ubuntu 24.04/systemd 客体。验收覆盖客体内的 Agent、独立 Runner 和 Bash 原生 PTY。GSM 从镜像创建游戏容器、管理其生命周期及接入 Engine TTY 属于后续能力。

| 早期候选包的预验 | 实测结果 |
| --- | --- |
| Windows 11 x86_64（构建 26300） | 实际离线安装、仅插件热装/热换、Worker 同包重载和正常 Agent 停启。修复标准句柄继承后，原 Runner 和探针 PID/启动时间保持、Agent `bootId` 更新且 `nodeId` 不变；原 `RunRef`、内存挑战、递增计数、输入及 `91×31`、`92×32` 的尺寸读回有效。另一次通过安装菜单更新 Agent 本体，确认原 `cmd.exe` 会话仍在。浏览器标准表单已创建实际会话，并验证了明确停止；浏览器完整双模式交互尚未通过。ConPTY 独立探针另验证参数、尾输出、自然退出码、停止整棵 Windows Job 及命名管道的账户隔离。 |
| Linux x86_64（指定机上的独立 Ubuntu 24.04/systemd 255 容器） | 实际执行同目录 `bash gsm-setup.sh` 首装空节点、热装和启用 PTY、同包重载。使用**显式工作目录**的探针，通过安装菜单停启 Agent，原 Runner 在独立 cgroup 中保持，原挑战值、计数、输入和尺寸恢复有效；活会话拒绝卸载，最后自然退出码 `23`。原宿主 `gsm-agent.service` 未停启或覆盖，单元 SHA-256 始终为 `4e9a03151e78753bd592fd5ae94e6f0f6136f8875d2e6ad9f52c7493326b591e`。 |
| 自动化 | Windows 较早快照 `cargo test --locked --workspace`：131 通过、4 项隔离/手工夹具按设计忽略；Linux 较早快照：宿主/SDK/传输 40 项、安装器 17 项、PTY 20 项通过。新的原生尾部改动晚于这些结果，不能沿用这些数字判定最新工作树全绿。 |

**最新候选包与实测**

| 平台 | 离线包 / SHA-256 | 同目录入口 / SHA-256 |
| --- | --- | --- |
| Linux x86_64 | `r1-FzdeBI`，`9e478f588d80db93c4f20e12e5305b1b7e548a0a6de6541b2fa3aae069650e5c` | `gsm-setup.sh`，`b5524ac3506c8eb4112a69f005eeb28ec112ae2fc8739f0ec418b332105176d2` |
| Windows x86_64 | `r1-zxmPGH`，`fda4d3b93d7cd42f76ae33228c04e7d578cb4bb8a52b6115e23f1a0618da1668` | `gsm-setup.exe`，`97315052a84ed4abf22560a5fcdb365113101149b30e4f65cac4cec38b4be5da` |

**交接复核（2026-12-06）。** 本地的两套压缩包和安装入口共四件文件，SHA-256 均与上表一致。两个归档均包含 `terminal.pty` 和两个示例插件。当前提交在本机执行 `cargo test --offline --locked -p gsm-plugin-terminal-pty`，34 项通过，1 项由父测试调用的子进程夹具按设计忽略。以下安装、浏览器和 Linux 行为来自原验收实测。

- **Linux 安装与交互。** 同目录入口在 `/tmp` 为 `noexec` 时成功进入管理菜单。先用 `r1-lrteox` 更新框架、单装启用 PTY，再用 `r1-BViubX` 单独更新调试客户端。两个包的 Agent 与 PTY 摘要相同。关联的浏览器从标准表单以空工作目录创建 Bash，实际目录为 Runner 的状态目录。真实键盘验证中文、Tab、上方向键和 Ctrl+C，Ctrl+C 中断前台 `sleep` 后原 Bash 仍可输入。已修复 CSP 阻止 xterm 动态样式的问题，更新后 ANSI 红色计算样式为 `rgb(204, 0, 0)`。高级模式在原 `RunRef` 实发 Base64 输入和 resize，回执 `92×28` 与子进程 `stty size` 的 `28 92` 一致。网页确认停止后收到持久任务成功和退出事件。
- **Linux 持续运行与退役。** PTY 同包热重载代次 `8 → 11`，原 Agent、无关 Worker、Runner 和 Bash 保持。另测无关插件重载与指定 PTY Worker 强停后重新启用。安装菜单停止并启动 Agent，节点标识保持、`bootId` 更新，Runner PID `2146` 与 Bash PID `2279` 保持，网页重新在同一运行上读回原随机值。Runner 在独立 systemd cgroup。活会话阻止卸载。停止会话后对容器内 Runner 注入异常退出，Agent 撤回能力，安装菜单禁用并卸载 PTY，清除端点和私有状态并保留 `terminal-pty-owner-history` 诊断，Agent 运行代次不变。
- **Linux 协议与局部回归。** [真实节点验收驱动](../crates/agent/tests/pty_release.rs)连到安装后的候选包，覆盖重复提交、含空格和引号的参数、错误令牌与运行代次、非法尺寸、慢读输出缺口、自然退出码 `23`。`cargo test --locked -p gsm-plugin-terminal-pty` 通过 27 项，含 pidfd 清理独立前台进程组、保留无关进程、自然退出清理后台成员、在途创建收尾及异常所有者退役。调试客户端 13 通过、1 项手工夹具忽略，workspace 检查通过。
- **Windows 旧标记恢复。** 旧候选曾在菜单卸载时归档失联 Runner，但留下未确认的 `worker-4.running`，重装被拒绝。新候选只升级 Agent 和客户端，按 **2 → 2** 停止，再按 **5 → 3** 重试待卸插件，实际移除旧标记和版本目录；两个无关插件及旧 Runner 诊断保留。没有人工修改安装状态。随后单独重装、启动、启用 PTY。测试宿主的 Windows Job 禁止独立子进程脱离，调用会如实失败；改从同账户普通桌面打开同一个安装入口后正常启用，不放宽 Runner 的生命周期保护。
- **Windows 浏览器双模式。** PowerShell `5.1.26100.10068` 通过正规安装后的端点输出 PID `28076`、中文和内存标记；此前扩展 DOS 路径引起的 `-65536` 未再出现。切高级模式发送 resize `902` 和输入 `903`，实际尺寸 `92×28` 与 PowerShell 读回一致。验证 ANSI 红色 `rgb(204, 0, 0)`、Ctrl+C 中断前台 `Start-Sleep` 后原 Shell 可继续输入，以及自然退出码 `23`。第二会话 `cmd.exe` 响应实际输入并收到停止任务成功和退出码 `1`；第一个 PowerShell 原状态不变。真实安装节点的协议验收驱动通过重复创建、带空格和引号的参数、错误令牌及运行标识、无效 resize、慢订阅缺口、活动会话保护和自然退出。Windows 局部测试另用真实管道制造 `231`，占用时等待，释放实例后正确握手；未对安装实例逐次记录 OS 错误码。
- **两端上线期间换版与异常退出。** Linux Bash `3479` / Runner `3427`，Windows PowerShell `28076` / Runner `11232`，异常终止各自核对过的 Agent 后仍保持 PID 和启动时间。经实际菜单重新启动，`nodeId` 保持、`bootId` 改变，网页恢复原 `RunRef`；两边离线时尝试写入的测试变量均未在重新附着后出现。之后分别从实际离线包只换 Agent，到上一构建再升级回当前构建，原 Shell 回读保存的内存标记与 `92×28`。两端还用合法摘要但握手身份错误的 PTY 测试包从菜单发起更新，候选未切路由，旧会话仍可输入。活会话的菜单卸载拒绝包含实际 `RunRef`。Linux 第二 Bash 的显式停止也未影响原 Bash。
- **Linux 当前候选首装与全卸载。** 另用全新、无网络的独立 systemd 容器，以 `/tmp` 的 `noexec` 配置运行同目录入口。默认全选安装 Agent、调试客户端和三个插件，回读真实节点健康，按原菜单启用 PTY。全卸载后三个 systemd 单元均为 `not-found`，Agent、Runner、监听端口、程序、插件、接入文件不再存在，预放的无关哨兵文件保留。同一入口回到首装；仅移除本次新建的容器。原宿主服务 PID `928` 和单元摘要保持。
- **当前自动化。** Windows `cargo test --locked --workspace` 134 通过，4 项隔离/手工夹具按设计忽略，真实节点协议夹具另行运行通过。涵盖活的历史 Worker 映像拒绝恢复、退出后放行、历史载荷缺失拒绝及不影响无关插件。Linux 当前构建 Agent 18 项、安装器 17 项、PTY 27 项通过；早期调试客户端的有效结果与 0.3.0 缺口仍单列。

- **Windows 当前包首装与全卸载。** 经授权，用原菜单全卸 `NodeClean`；异常退出留下的第 9 代标记在再次确认时通过同一恢复分支清理，原失联诊断摘要不变。当前用户无安装登记后，从本机桌面用同一入口在 `NodeFresh1206` 默认全选首装，浏览器确认启用前没有终端能力。启用后 PowerShell Tab 补全、上箭头、关最后一个标签页再打开原运行均通过。PTY 同包热重载 `3 → 4`，无关插件代次不变；另测独立重载及精确强停，再启用 PTY 为第 `6` 代，原 PowerShell PID `21332` 不变。正式菜单停机至少 5 秒时，控制台探针 PID `13992` 保持，重启后同一挑战的递增计数和 `92×32` 子进程尺寸读回通过。最后全卸载确认无登记、进程、端口、载荷和凭据残留，哨兵保留，同一入口回到首装。
- **Linux 当前包补充。** 最新已安装节点重新运行带慢读淘汰的真实协议验收，通过。正式菜单停 Agent 至少 5 秒，原 Bash 输出的计数在离线时推进；再上线取回 `offline-count-30`。同包 PTY 热重载 `32 → 33`，echo/identity 保持 `30/31`。关闭最后一个浏览器标签页再打开，原 Bash PID `4819` 回读内存标记，最后自然退出 `23`。

**运行边界与隔离收尾**

- 对有未确认激活意图的 `Starting` owner，退役仍保留启动保护。无激活意图、Runner 锁可独占且本机端点不存在时，显式退役才记录遗失。自动启用不会据此替换原所有者。Windows NTFS 恢复仅适用由安装器管理且保留版本载荷的节点；残留无法识别的暂存目录、载荷损坏或无法验证的卷会继续阻止恢复。两端异常退出复测不代表 Runner 崩溃后可以恢复原进程；旧 0.3.0 的未验收项不由 R3a 抵销。
- R3a 收尾时，Windows 保留两个隔离目录的日志与旧失联诊断，测试登记、客户端和浏览器监听已清理。Linux 原隔离容器 `gsm-r3a-ncivvpna`（`192.168.10.66:/root/Code/GSManager4/pty-r3a.NcIvVPNa`）保留 Agent 和空闲 Runner，测试 Shell、探针、客户端和转发已清理。第二个容器核对全卸后移除。测试期间记录的宿主服务 PID 和单元摘要属于当时的基线。
- 交接时只读确认原 Docker 测试容器仍在运行，宿主 `gsm-agent.service` 为 `active`。本次读取到宿主 PID `46029`、单元 SHA-256 `645a343fc714e794c9268d750a6310803112dca71b23ecbdae353fc6a1f08f1b`，与上面的历史基线不同。此次复核只查询容器和服务状态、读取摘要。
- 验收用包保留在 [Windows 构建目录](../.gsm-dev/releases/r1-zxmPGH/) 和 [Linux 构建目录](../.gsm-dev/releases/r1-FzdeBI/)；Linux 本地副本与指定机上的原档及入口逐一核验 SHA-256。
