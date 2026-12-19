# GSM-agent 使用文档

## PR 检查

向 `main` 提交或更新 PR 时，[Agent 拉取请求检查](../.github/workflows/pr-checks.yml)在 Linux 和 Windows x86_64 上运行 Rust 锁定依赖测试，以及 Go 出站插件测试和 `go vet`。Rust 不审查独立调试客户端，不运行已标记 `ignore` 的正式包、现场或辅助夹具测试。检查不签名打包、不发布，也不连接在役节点。现有 Rust 代码尚有格式差异，本工作流暂不设置全仓格式门禁。

审查时在 PR 的 **Checks** 查看 `Agent / ubuntu-22.04` 和 `Agent / windows-2022`；首次确认运行成功后，可将两项加入 `main` 的必需状态检查。

## Windows SteamCMD 空缓存安装修复：PR #2 历史验证（2026-12-12）

以下为原 PR 的历史记录，当前交付见[Steam 游戏部署插件](#steam-deployment)。原 PR 构建以 `82b4f22` 为基线，`steam.deployment` 为 0.1.2，以包摘要区分新旧构建。Windows 私有 SteamCMD 首次运行缺少目标应用元数据时，Soldat 638500 可复现 `Missing configuration` 并以 8 退出。下载参数在登录后增加 `+app_info_update 1 +app_info_print <AppID>`，先取得目标配置，再执行 `+app_update`。不修改 Linux helper、登录挑战或成功判断，不自动重放失败任务。

验证：Windows x86_64 Release 构建通过；局部测试 23 项通过。另显式运行真实联网测试 `soldat_cold_profile_downloads_with_private_console`，全新私有 profile、ConPTY 和独立下载目录在 134.42 秒完成安装，SteamCMD 退出码 0、成功输出与 `soldatserver.exe` 均已核对。测试临时目录由夹具清理，未启动游戏。全新缓存只加 `app_info_update` 仍返回 8，加目标 `app_info_print` 后成功。账号下载、Valheim、Linux、面板端到端尚未验证，不承诺消除其他原因的非零退出。

交付使用开发菜单「2 → 2 指定插件 → steam.deployment」。更新时将重新构建的离线包与同目录入口一起保存，只选择 Steam 插件，或从面板统一升级入口上传该包。先核对在途任务终态再更新；失败任务不自动重试，更新后重新发起安装。回退用旧插件包，不删除游戏目录或账号缓存。

本轮测试产物、下载目录、开发节点状态及缓存已按负责人要求清理，不随源码提交；使用前须重新构建并初始化开发节点。历史构建摘要仅作追溯：Windows 插件包 SHA-256 `95AE77DB6C82AE4447C791110EE60DFAC909C8DDC6931AB351A033152DE52B33`；安装入口 SHA-256 `E44879F960142D4EAA49101A51312C5EC67D6297513CE731D6112F7BFA28C16E`。没有更改正式安装。


从这里安装节点、管理插件、连接调试客户端、使用实例、终端和文件管理。Windows 与 Linux 使用相同的菜单编号。各功能的可用范围以相应版本和实际验证为准，R4a 出站联网的验收不替代 R4b 文件管理或浏览器直传验收。

[首次安装](#install) · [更新、启停和卸载](#update) · [插件管理](#manage-plugins) · [Steam 游戏部署](#steam-deployment) · [连接调试节点](#client) · [进程实例](#instances) · [原生终端](#terminal) · [异步任务](#async-tasks) · [文件管理](#file-manager) · [出站联网与传输 SDK](#network-egress) · [底层 CLI](#manual-cli) · [开发菜单](#development-menu) · [验证范围](#verification)

<a id="install"></a>

## 首次安装

1. 从可信来源取得同一平台、同次发布的**压缩包和安装入口**，放在同一目录。Windows 双击 `gsm-setup.exe`（配 ZIP）；Linux 执行 `bash gsm-setup.sh`（配 TAR.GZ）。不要解压，不需要网络下载、Git 或 Rust。安装器从自身所在目录读取包，不要求特定包名；有多个可用包时会列出让你选。组件和 SHA-256 由包内 `release-manifest.json` 描述；摘要检查不能替代对来源的信任。含 Agent 的包还提供 `docs/agent-descriptor.bin` 供 gRPC 调试。
2. 选 **4 从同目录离线包安装**，核对平台、安装位置和组件。新套件首装默认勾选随包提供的 Agent、Panel 及兼容的默认插件，其中包括**出站联网**和**节点文件管理**；**独立调试客户端**和**所有示例插件**默认不勾，可按空格手动选装。选中节点文件管理只代表安装；Linux 仍需明确选择并确认授权目录，直接回车可暂不授权。选本机可信账户控制的目录，不用共享临时目录、游戏数据目录或可被其他账户替换程序的位置。
3. 看到健康检查通过后可以关闭菜单。Windows 用**当前用户**在后台运行，不主动请求提权，不是系统服务，不保证无人登录时开机启动。用管理员窗口（包括 Windows Server 的内置 Administrator）打开安装器时，会显示警告，但仍可安装和管理。本次操作启动的 Agent 及其插件继承管理员权限；只使用可信的离线包、插件和节点客户端，不需要提权时建议从非提权窗口启动。已经在运行的 Agent 不会因重开菜单而改变权限。Linux 用 systemd 和专用低权限账户；安装/管理服务时按脚本提示授权，服务账户需能穿过安装目录的上级目录。不必为各 Worker 单独开终端。
4. 默认管理地址是 `https://127.0.0.1:4941`。其它电脑需连接时，在 **7 高级设置 → 2 网络设置** 指定监听端口、地址和客户端可达的公布地址（例如 `https://192.0.2.20:4941`，请换成实际节点）。默认自动生成自签证书，不需要手工办证书。仅在可信内网或加密隧道中确需明文时，显式选择 HTTP/2 明文，改用 `http://` 并留空指纹；令牌仍必填，但令牌与数据不会加密、也不验证对端身份。服务不会从 HTTPS 自动降级。按提示确认重启，再导出匹配的接入信息。

### Windows 单机首装提示 `127.0.0.1:4941` 试绑超时

旧安装器只等待 250 毫秒，Windows 上正常的空闲回环端口也可能来不及返回连接拒绝。用含修复的 Windows x86_64 签名包及配套 `gsm-setup.exe`，关闭旧入口，再选「单机」重试。无需关防火墙、放开监听地址或更换默认端口。若新入口明确提示已存在 TCP 监听，先核对占用进程，不要直接结束未知进程；若仍提示无法确认，则保留错误原样排查来宾机网络。新版预检可能比旧版多等几秒，实际端口占用和绑定失败仍会阻止安装。

已安装的节点通过同目录新版入口选 **4** 更新 Agent 本体；保留旧套件和数据备份以便按正常回退流程恢复，旧构建可能再次遇到该误超时，不建议用于重新首装。

**本地交付（Windows x86_64）：** Agent 0.8.0（`6063e75` 加本次监听修复）、Panel 0.1.11（`d618eb9`）、安装入口 0.1.0。`gsmanager-windows-x86_64.zip` SHA-256：`31f2c84f37b1c6ccb2261bba416e2117ae2b7a8b18a84956367d2e22735a1fa1`；配套 `gsm-setup.exe` SHA-256：`45b4d7dcfdd264978b0cf0cdacaecc58169bc828d81bb63c6338e4921319cd35`。Release 构建完成，用既有受信公钥核验签名并复核 28 项载荷；安装入口的 `--help` 正常退出。

**验证：** 8 项 Windows 监听测试通过，覆盖空闲 IPv4 和双栈固定端口重绑、真实占用、IPv4/双栈冲突和显式 IPv6 回环。已构建交付，未在目标虚拟机执行安装或更改配置；Linux 未重建。

### 完全卸载后重新选择部署模式

Agent 和面板都已卸载、没有待恢复事务且未保留面板业务数据时，重新打开安装入口，选择「从同目录离线包开始安装」并选定包，即可再次选择单机、多节点管理节点、多节点进程节点或自定义。卸载留下的日志、目录归属记录和面板网络设置不再跳过此步骤，无需手工清理。若快捷模式将替换旧面板网络设置，安装前的确认会提示；要沿用原设置，可返回选「自定义安装」。

仍安装着任一组件（哪怕已停止）时，继续走管理菜单；明确保留面板数据库的重装继续沿用已有数据，未完成的事务仍须先恢复。

**本地交付：** 安装入口 `0.1.0`（`f160fe5` 加本次修复）。只替换同目录的安装入口，沿用同一发行方信任的对应平台签名离线包，不重新打包 Agent、面板或插件。回退时只需换回原入口，但旧入口可能再次跳过部署模式；不用回退组件或删除数据。

| 平台 | 安装入口 | SHA-256 |
| --- | --- | --- |
| Windows x86_64 | [gsm-setup.exe](../target/delivery/setup-reinstall-modes-20261219/windows-x86_64/gsm-setup.exe) | `be4dc6bf81629e13f7bd35f05ad536ae328d4d782cfe74bc5140a699b620076f` |
| Linux x86_64（glibc ≥ 2.30） | [gsm-setup.sh](../target/delivery/setup-reinstall-modes-20261219/linux-x86_64-gnu/gsm-setup.sh) | `d9e031c5055a0a94b5f4321556fa8f5ceb243754996d1925ae565af0ef158854` |

**验证：** Windows 安装器局部自动化 57 项通过，2 项预设忽略；新版入口 `--help` 正常退出。Linux 交叉编译成功，脚本语法、内嵌程序和摘要已核对。已构建交付，未实测两端的真实安装、卸载及重装流程。

<a id="update"></a>

## 更新、启停和卸载

- **选装/更新**：放入新包，重开同一入口选 **4**。已有安装直接回车表示不更改。按每项的已装版本、包内版本、构建摘要和兼容性明确勾选；同版本不同摘要也可能是新构建。未选的组件、包中没有的组件都保留；损坏载荷不应用，不下载替代包。只更新插件只替换相应 Worker；只在 Agent 本体变化时重启原本在运行的节点，已停止的节点不会因为更新而启动。
- **无包管理**：保留新版安装入口即可。`1` 看真实状态，`2` 启停/重启，`3` 重载，`5` 管理插件，`6` 卸载，`7` 高级设置，`9` [更新运行环境](#engine-access)，`0` 退出。开发菜单不管理正式安装。
- **停止所有 GSM 进程（本安装）**：选 **2 → 2** 并输入 `y`。正常停止 Agent 及插件 Worker，再退出空闲的独立 Runner 和本安装的调试客户端。Linux 还停止文件执行器及对应的激活单元。其他安装、开发工作区、Docker 服务和容器不受影响；节点配置、文件授权、实例数据和开机设置均保留。原生实例或 PTY 仍在运行时，请先从客户端显式停止对应运行再重试；菜单不会强杀游戏或会话。若只完成部分步骤，按报错处理后重新选择 **2 → 2**；**2 → 1** 恢复 Agent 及所需的 Linux 激活单元，客户端可另行打开。**2 → 3** 仅重启 Agent，不执行全停。已有独立 Runner 的存量节点先应用同包的新版 Agent，再使用新版安装入口。
- **完全卸载**：先关闭调试客户端，从 **6** 核对并确认。移除程序、后台登记、插件及本节点凭据；保留日志、客户端资料、导入文件和无关数据。Linux 保留锁定的服务账户 `_gsm_agent`，防止原 UID 被重新分配。已复制到其它机器的接入信息不由节点远程清理。不要删除整个安装父目录。

<a id="manage-plugins"></a>

## 启用、更新、禁用和卸载插件

安装入口选 **5 管理插件**，或在调试客户端选择目标节点后展开 **插件管理**。手动选装并启用 `demo.echo` 即可试用回显；另一个独立示例是 `demo.identity`。禁用保留文件、配置和禁用选择，重启后不自动启用。正常停止会等待收尾；只有核对了指定节点启动标识及 Worker 代次后才明确强停。强停会使在途操作的结果不明，不会停止 Agent 或无关插件。卸载先禁用、确认退出，再清理自己的载荷；显示“卸载未完成”时按原因重试。

**Windows 旧 Worker 阻塞卸载：** 若上一轮卸载提示无法确认 Worker 退出，并显示“卸载未完成”，先仅更新 Agent 本体，再从 **2 → 2 停止 Agent**，回到 **5 → 3 卸载一个插件**并重新确认该插件。只在节点状态独占时检查保留的本机 NTFS 载荷，不启动或强停旧 Worker，也不替代独立所有者检查。仍在运行、缺失或无法验证的载荷会阻止继续；此流程只用于由安装器管理、未手工移动或替换载荷的节点。不要手删 Worker 标记。Linux 的旧标记不使用此映像检查。

从调试客户端安装插件时，由节点管理员先把可信离线包放入节点的 `<安装目录>/state/plugin-packages`（无需解压），保留节点状态目录的账户和权限。刷新候选并点击要安装的那一项；节点不自动执行目录中的包，不带装其余组件。平台/架构、Agent 版本、IPC 或依赖不满足会显示具体原因；按提示先启用所需依赖、反向处理依赖者，或提供对应平台/版本的包。安装完成可移走离线包。

管理接口自 Agent 0.2.0 提供。高级模式的 `ListPlugins` 请求为 `{}`；写操作的 `requestId` 关联回执。除 gRPC 状态外还要看 `applied` 与 `problem`。断线无回执先刷新实际状态，不直接重发。

<a id="plugin-configuration"></a>

### 插件配置和重载

**调试客户端（API 1.8）。** 连接节点，展开 **插件管理 → 已装插件 → 编辑配置**。`demo.identity` 的节点标签、`process.native` 的日志容量和 Linux `process.docker` 的套接字路径可直接在字段表单编辑。已有配置不迁移；其他插件的普通 JSON 对象也可编辑。切到 **原始 JSON** 可修改对象结构、复杂值或修复原文件的语法。不能无损表示的文件直接显示原文；超过 `256 KiB` 或不是 UTF-8 的文件需要在节点本机修复。

- 已启用项点击 **保存并重载**；原位应用保留 Worker 代次，停启式重载会短时影响此插件的管理调用。禁用项有配置时可 **保存**，但不会启用；下次启动仍由插件验证字段。无配置声明且无现有文件的插件不显示入口。管理重载不主动停止游戏、容器或独立 Runner。
- 文件、插件代次或节点变化后，旧草稿不会覆盖现值。失败时编辑器保留草稿，可点 **读取节点当前配置** 对照，确认后再采用现值。明确拒绝时节点尝试恢复旧文件；Worker 未就绪或结果未知时先回读配置、刷新插件状态，必要时查插件业务结果，不自动重发。外部进程仍可直接编辑文件，避免与远程保存同时进行。
- 若中断后节点提示有未解决的恢复记录，先在节点本机备份并核对当前 JSON 和同名 `.pending-config` 中的 `original`。只有确定要保留哪份并已单独保留原数据后，才移走该恢复记录并重新检查或手动重载；不要公开记录内容。降级前也要处理未决记录，已提交配置可由原版本直接读取。远程编辑不跟随链接或重解析点，原本以链接管理的配置继续走本机流程。
- 高级模式使用 `PluginManagementService/GetPluginConfig` 发送 `{"pluginId":"demo.identity"}`，再用 `SavePluginConfig` 携带 `requestId`、相同 `pluginId`、读取返回的 `expectedRevision`（取 `revision` 的值）和 `jsonText` 文本。涉及配置的请求和正文不留在客户端历史、草稿缓存或日志。显式明文节点不加密这些内容，请仅在可信网络或加密隧道内使用。

**本机编辑和手动重载（API 1.4 起）。** 新旧节点仍可使用原流程：

1. 在节点安装入口选 **5 管理插件 → 4 启用插件**。提供配置的插件首次启动时会写入默认 UTF-8 JSON。在 **1 查看状态与版本** 查看对应的本机配置路径。文件位于 `<节点状态目录>/plugin-config/`，名称为插件 ID 的 SHA-256 加 `.json`，与安装的包版本无关。没有配置声明的插件（如 `terminal.pty` 和 `demo.echo`）无需准备文件。启用后修改 `demo.identity` 的配置为 `{"label":"我的节点"}`，可以用调试客户端的 `identity` 动作验证当前值。
2. 保存文件后，从安装入口选 **5 → 2 重载一个插件**，输入插件 ID。也可以在调试客户端的 **插件管理** 列表中点击 **重载**；高级模式用 `PluginManagementService/ReloadPlugin` 发送 `{"requestId":"reload-01","pluginId":"demo.identity"}`。配置由节点本地文件读入，管理请求只携带插件 ID 和请求号。
3. `demo.identity` 在原 Worker 内验证和应用，新 `label` 生效而 `workerId` 与代次保持。没有专用钩子的插件会停止旧 Worker 并确认退出，再启动同包的新代次。依赖者可能短时无法接受新请求。PTY 管理流断开后按原 `RunRef` 恢复，独立 Runner 继续持有终端。包更新和回退仍先让候选 Worker 就绪再切换。
4. 自定义钩子失败时配置快照保留原值。默认停启过程中，停止未确认会阻止启动新代次；已停而重新启动失败会显示“已启用、未就绪”。按回执修复本机配置后重新重载。已禁用的插件用启用操作读入配置。管理回执丢失后先查看实际状态或插件输出，原位重载成功时代次也会保持。

**插件作者**使用 `PluginConfig::new(default)` 定义一份可序列化的配置，选择 `Hooks::with_config(config, validate)` 和默认停启，或选择 `Hooks::with_config_reload(config, validate, apply)` 注册原位应用。`apply` 取得两个 `Arc<T>`，分别是旧值和候选，成功后 SDK 才发布新快照；普通动作通过 `current()` 读取快照。无文件需求的插件也可单独用 `Hooks::on_reload`。每个 Worker 选用一种重载钩子。钩子需异步让出执行权并可取消，三秒内完成；外部资源先准备，成功时再切换。配置上限 256 KiB，校验失败不会覆盖磁盘文件。日志和回执请勿携带配置秘密。

升级框架时使用同版安装入口。旧安装器以代次变化判断重载，原位重载可能被它误报失败。回退到旧 Agent 前先禁用或使用兼容旧框架的插件版本。保存配置备份，升级、回退及卸载均保留本机配置文件。

<a id="steam-deployment"></a>

## Steam 游戏部署插件

本节是 `steam.deployment` 0.1.0 的 **Agent 接口**，不包含正式 Panel 页面、游戏市场清单或自动创建实例。需要 Agent ≥ 0.8.0、`process.native` ≥ 0.3.3；Linux x86_64 还需 `process.docker` ≥ 0.2.4 与目标节点的本地镜像。Windows x86_64 不使用 Docker。选装时将同平台压缩包和同次构建的安装入口放在同一目录，打开入口选 **4**，选中本包的 Steam 插件及相应实例提供方；Steam 插件不默认选中。旧原生 Runner 尚在运行时先安排停服窗口，在排空后重载原生插件让新版 Runner 接管，不能强停旧游戏来完成热更。Linux 已有 Docker 宿主配置继续使用，必要时从同一入口 **9 更新运行环境** 核对；插件不提权、不拉镜像。

- Windows 提供节点本机包含 `steamcmd.exe` 的**工具目录**，不是游戏目录。先调用 `environment.get`；若 `probeRequired` 为真，提交 `environment.probe.submit`，核对原任务成功后重读环境。工具变动需要重新验。SteamCMD 自有启动与更新在私有运行上下文，首次探测可能联网。
- Linux 手工准备 `docker.io/xiaozhu674/game_container:steam-games-latest`。插件按实际 Engine 精确匹配本地标签，再核对 `linux/amd64` 并按完整镜像 ID 创建 helper。写入游戏目录的 `/data/server`；游戏容器不挂载 Steam 账号缓存。只对通过预检的节点展示可部署游戏。
- 未登录默认匿名。首次登录并确认新进程不输入凭据即可复用后，首个账号成为本节点当前账号；以后新部署默认复用该账号。管理员可切换当前账号或显式选匿名；已提交任务及旧实例维护沿用其绑定，不因切换发生漂移。删除只针对当前节点原账号的缓存；切换不删除缓存。Steam 拒绝或撤销授权时提示重新认证，不自动改用另一账号或重发密码/验证码，也不承诺 Steam 永不再次要求校验。
- 只从受信且不记录秘密正文的客户端输入认证资料；不要用通用请求历史、终端录制、命令行、截图或聊天传递密码、验证码或缓存。设备确认由 Steam 官方应用处理；无法明确识别的提示不收秘密。优先用 Agent TLS，节点显式配置明文时链路不加密。

### Agent 接口交接

同一节点连接上使用 `PluginService/Invoke`，`pluginId=steam.deployment`，普通字段为 camelCase；版本和 AppID 用十进制字符串，操作/账号/实例标识用 UUID。提交动作回 `{task}`；原回执不明时使用 `TaskService/GetTask` 的 `submissionKey={pluginId,action,requestId}`，其中 action 是下表括号内的宿主持久动作。查询不得重发任务；受理不是安装完成。身份、角色、市场预设、正式实例保存和 Panel 审计均由后续 Panel 接线负责。

| 动作 | 请求与回执要点 |
| --- | --- |
| `environment.get` / `environment.probe.submit`（`environment.probe`） | Windows `{steamcmdDirectory}`，Linux `{}`。前者返回 `ready`/本机平台与阻塞证据；探测为持久任务。 |
| `accounts.list` / `accounts.active.set` / `accounts.delete.submit`（`accounts.delete`） | 列表 `{}`，返回 `accounts` 与 `activeAccountId`；写入 `{accountId}`。账号缓存不返回。 |
| `auth.begin`（`auth.run`） | `{environment,loginName,accountId?}`；新增省略 `accountId`，重认证提供原账号 ID。缓存新进程无交互核验成功后返回 `account`、`cacheVerified:true`。 |
| `auth.status` / `auth.respond` | 前者 `{taskId}`，返回 `{task,interaction}`，活跃时 `interaction` 含 `accountId` 与可选 `challenge:{id,kind,expiresInMs}`。类型为 `password`、`emailCode`、`guardCode`、`deviceApproval`。只在期待输入的挑战提交 `{taskId,accountId,challengeId,value}`；接受只说明已消费，等原任务终态。设备批准不发 `value`。 |
| `deployment.submit`（`deployment.run`） | `{environment,game:{action,appId,directory,instanceId?,revision?,confirmReinstall?},login?}`。`environment` 与预检相同；`action` 为 `install/update/validate/reinstall`。维护需要原 `instanceId` 和 `revision`；重装还需 `confirmReinstall:true`。`login` 省略或 `{mode:"current"}` 时，新装使用节点当前账号，维护使用原部署绑定；`{mode:"anonymous"}` 或 `{mode:"account",accountId}` 可显式选择。成功回 `completed,appId,directory,accountId`；正式实例应由 Panel 在确认完成后保存为停止态。 |
| `operation.get` / Linux `operation.reconcile` | `{taskId}`。查询原宿主任务；Linux 可提交独立核查任务，按原身份停止/清理遗留 helper，确认后释放占用，不改写原未知终态、不重新下载或清理游戏目录。Windows 不能确认原本机进程或原目录状态时保留占用，需本机核对，不能盲目回退。 |

更新不加 `validate`；首次安装、校验、重装加 `validate`。SteamCMD 参数独立传递，并按 [Valve 的顺序](https://developer.valvesoftware.com/wiki/SteamCMD#Downloading_an_App)先设置安装目录再登录。重装只接受有首次部署证明且最初为空的独占目录；先核对原运行停止、目录身份和认证，再清理其内容，保留目录本身。遇到链接、子挂载、目录替换或无法核实共享关系时拒绝或保留未决记录；不能把部分清理报成成功。任务未知时保留已下载内容与原任务号，不重新创建实例。禁用/卸载 Steam 插件不会撤销 Valve 授权，也不会停止正常游戏。回退先结束 Steam 任务、核对占用及遗留 helper，再从同一安装入口移除 Steam 插件或安装可信旧包；不要先换回不认识维护占用的实例提供方。

### 公开分支查询与指定分支部署（`steam.deployment` 0.1.8 / `process.docker` 0.2.13）

在上一版之上增加两项 Agent 接口能力，正式 Panel 页面另行接线：匿名查看某个 AppID 的公开分支，以及在安装、更新、校验、重装时显式指定分支。未填 `branch` 时发往 SteamCMD 和 helper 的请求格式与 0.1.7 相同。另有一项对所有部署生效的变化：每个下载阶段退出后都会读取安装清单，清单缺失、损坏或编码非法时即使未指定分支也返回结果未知。Windows x86_64 使用节点私有 SteamCMD；Linux x86_64 需要 `process.docker` ≥ 0.2.13 才开放分支查询与指定分支，旧 helper 仍可完成未指定分支的部署。

| 动作 | 请求与回执要点 |
| --- | --- |
| `environment.get` | 回执新增 `inspectAppInfo`、`betaBranch` 能力位，为 `false` 时不要提交对应的分支请求。Windows 恒为 `true`；Linux 由 helper 预检返回。 |
| `branches.submit`（`branches.list`） | `{appId,environment?}`。只读、匿名，不占安装目录、不绑定账号；整个查询含停机确认限 90 秒，可协作取消。成功回 `{appId,available:true,publicBuildId,branches:[{name,buildId,description,timeUpdated,licenseRequired}]}`，`public` 排在最前。应用元数据不公开时回 `{appId,available:false,reason:"anonymousAppInfoDenied",branches:[]}`，不算失败。 |
| `deployment.submit`（`deployment.run`） | `game.branch` 可选：1–64 位字母、数字、`.`、`_`、`-`，不以 `-` 开头。显式填 `public` 同样向 SteamCMD 传 `-beta public`。成功回执增加实际安装的 `branch`。 |
| Linux `operation.reconcile` | 原任务为结果未知的 `branches.list` 时也可核对：helper 确认已清理后删除该任务的临时目录。 |

失败与重试：`[STEAM_BRANCH_LIST_TIMEOUT]`（90 秒总预算内未完成，含停机确认）、`[STEAM_BRANCH_LIST_FAILED]`、`[STEAM_BRANCH_LIST_OVERFLOW]`、`[STEAM_CONNECTION_FAILED]`，以及提示「process.docker 更新至 0.2.13 或更高版本」，均表示当前不可用，可以稍后重试；`[STEAM_IMAGE_MISSING]` 需先手动准备镜像。`OutcomeUnknown` 表示不能确认原操作结果——停机未确认、安装清单缺失、损坏或编码非法、目标目录身份改变——此时不要重发，先用 `operation.get` 查询原任务，Linux 再用 `operation.reconcile` 核对；结果未知期间目录占用保留。`[STEAM_BRANCH_MISMATCH]` 表示 SteamCMD 已退出但清单分支与请求不一致，已下载文件保留，请核对分支名或访问权限后重试，不会自动改用 public。分支名只拦截会被 SteamCMD 当作开关或命令的写法（如 `-beta`、`+quit`、含空白），返回 `InvalidArgument`。

更新与回退：用同平台同次构建的离线插件包及安装入口，在 **4 从同目录离线包安装**中选择 `steam.deployment`（Linux 同时选择 `process.docker`）更新，更新前确认在途任务已到终态。回退时从同一入口安装可信的 `steam.deployment` 0.1.7（Linux 的 `process.docker` 0.2.11）插件包，不删除游戏目录或账号缓存；旧插件不接受带 `branch` 的请求，回退后客户端应省略该字段。

### Windows 冷缓存配置预取与 Linux 首装阶段提示（`steam.deployment` 0.1.6）

本版集成 [PR #2](https://github.com/GSManagerXZ/GSM-agent/pull/2) 的 Windows 修复，并在与上游同步时保留本地 0.1.6 的实现和回归测试。Windows 下载阶段在登录后、`app_update` 前依次请求 `app_info_update 1` 和 `app_info_print <AppID>`，再执行原下载或带校验下载，处理私有 SteamCMD 缓存缺少应用配置时的 `Missing configuration`。仅作用于 Windows 下载阶段，认证、登录缓存核验、探测、Linux helper、成功判定及任务重试策略不变。

Windows 冷缓存历史复现使用 Soldat AppID 638500：仅预取索引仍返回退出码 8；加入目标应用配置打印后，原 PR 记录的隔离 ConPTY 联网测试于 134.42 秒结束，SteamCMD 退出码为 0，并核对成功输出和 `soldatserver.exe`，未启动游戏。此为原 PR 在旧版 0.1.2 上的历史证据，不代表本次 0.1.6 实测，也不保证其它退出码 8 原因均被消除。

`app_info_print` 的引号包裹元数据行可能包含类似 `FAILED (Invalid Password)` 的普通文本。Windows 下载输出会忽略完整引号行作为错误或成功信号；独立认证错误、目标 App 的 `Missing configuration` 和安装成功仍按原解析处理。没有引入通用 VDF 解析器；未知或跨行输出格式不在本修复范围。

Linux 首次部署仍先下载，再以独立 SteamCMD helper 校验；任务 ID 与目录占用沿用原任务，两阶段均成功后才保存实例。校验阶段会区分等待连接、登录完成后等待校验输出、实际校验进度，不以连接提示或 `0 / 0` 冒充进度。此项仅改善状态报告，不改部署行为、超时或当前任务。

使用同平台同次构建的离线插件包及安装入口，在 **4 从同目录离线包安装**中仅选择 `steam.deployment` 更新；不会安装到当前开发节点或正式节点。更新前核对在途任务终态；如需回退，先结束 Steam 任务并核对占用，再从同一入口安装可信的 0.1.5 插件包，不删除游戏目录或账号缓存。

验证：Windows Steam 插件 33 项、维护协议 2 项通过；1 项需要真实 SteamCMD 和联网的 Soldat 测试保持忽略。Linux x86_64 GNU `cargo check --tests`、Windows Rust 格式检查及 `git diff --check` 通过。双平台仅构建和校验清单、架构及摘要，未运行真实 SteamCMD、未安装、未启停节点。包内 README 是构建时快照，最终 SHA-256 以本表和本次交付为准。未知格式元数据处理、其它 Steam 侧失败原因以及真实部署均未验证。

| 平台/架构 | 离线插件包 | SHA-256 | 同目录安装入口 | SHA-256 |
| --- | --- | --- | --- | --- |
| Windows x86_64 | [ZIP](../.gsm-dev/delivery/steam-deployment-0.1.6-20261212/windows-x86_64/gsm-agent-windows-x86_64.zip) | `1f4dc843ba960a4b5998f308a029483f398d992db64a557f4aec9a7ca23ae8c5` | [EXE](../.gsm-dev/delivery/steam-deployment-0.1.6-20261212/windows-x86_64/gsm-setup.exe) | `dee86ecdc541a6390b1af0b9c465907b0d1e489320ce2644fe6dc0fd11dfe94f` |
| Linux x86_64 | [TAR.GZ](../.gsm-dev/delivery/steam-deployment-0.1.6-20261212/linux-x86_64/gsm-agent-linux-x86_64.tar.gz) | `910150c4e5943ff6d4c30ebfd7a31affcf97a8b733d1bb249148db8d51010093` | [安装脚本](../.gsm-dev/delivery/steam-deployment-0.1.6-20261212/linux-x86_64/gsm-setup.sh) | `5a1f8a98e547bde1327eacfc5b5e62a26d98e78e0ca196b65c829c610b3002bc` |

### 历史交付和验证（`steam.deployment` 0.1.0）

`steam.deployment` **0.1.0**，配套 `process.native` **0.3.3**；Linux 另含 `process.docker` **0.2.4**。两个包均不含 Agent 本体、调试客户端或 Panel；应用到已有的兼容节点即可。按上文将同一平台两件文件放在同一目录，用 Windows EXE 或 Linux 脚本的 **4 安装/更新**入口明确选择组件。

| 平台/架构 | 同次构建产物 | SHA-256 |
| --- | --- | --- |
| Windows x86_64 | [离线插件包](<../target/steam-artifacts/windows/gsm-agent-windows-x86_64.zip>) | `c70d9e9ccf27eef14c8c16665dea2c4302b752ce35d2878d7f430e40be0a3208` |
| Windows x86_64 | [安装入口](<../target/steam-artifacts/windows/gsm-setup.exe>) | `72dd12568566e82aca3e65bbd29f0ade5d61a7fb3385b0193ca4cd9daa3f2aac` |
| Linux x86_64 | [离线插件包](<../target/steam-artifacts/linux/gsm-agent-linux-x86_64.tar.gz>) | `e67c4d442589864af7b000d4b667790f670e91cf81559e3c2557803abaa3c75a` |
| Linux x86_64 | [安装入口](<../target/steam-artifacts/linux/gsm-setup.sh>) | `91378c173ad9752d4123dda7136f49082c04c63fb28a37124b1045c84199bab8` |

- **已构建交付，未实测，待验收。** 两端清单及全部载荷 SHA-256 相符，Worker 二进制架构为 x86_64。Windows 相关自动化 82 项通过，4 项既有夹具忽略；Linux 相关自动化 143 项通过，另外 1 项 Docker 原代次强停断言在未改基线同样失败，最终定向测试排除了该项。自动化包含默认缓存绑定、并发应答单次消费、目录占用、运行中编辑不能隐藏旧工作目录、重装保留目录根和 SteamCMD 进度/参数解析。
- 未将制品安装到节点、未上线 Panel、未运行真实 Steam 下载或重装。真实 SteamCMD 首次登录、邮件/手机码、设备批准、跨启动缓存复用及 SteamCMD 自有日志和不同 Docker 用户映射下的写入权限仍待隔离验证；不要将夹具结果当作真实 Steam 认证验收。回退和未决任务处置见上文。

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

热换或禁用插件只影响订阅和入口；停止或重启 Agent 不自动停终端。更新 Worker 时先和现有 Runner 协商，失败保留原路由。Runner 自身退出或主机重启不承诺恢复活 PTY；先核对原会话和故障原因，不因连接失败就重做原操作。若确认不再需要原会话，可从同目录安装入口只卸载 `terminal.pty`，再重新安装并启用。卸载会检查所有者记录、本机端点和生命周期锁；若判定旧 Runner 已遗失，会保留诊断记录，原会话不会恢复。活动或所有者状态未确认时应拒绝卸载；不要手工删除节点状态目录或按裸 PID 终止进程。Windows 若在退役后启用时报“无法独立启动 Windows PTY Runner”（`os error 5`），检查启动 Agent 的环境是否将其放进不允许脱离的 Job；请从不受该 Job 限制的普通桌面终端重启 Agent 再启用，不改成在受管 Job 内直接运行。需要降级框架时先撤终端路由，保留原 Runner 和状态，恢复兼容版本后才可重新接入。

<a id="linux-pty-reboot-recovery"></a>

### Linux 独立 PTY：关机后仍显示“有故障”

`terminal.pty` 0.1.1 修复 Linux 节点关机后旧 Runner 状态阻塞独立终端启动的问题，只需维护这一项插件。正常停止时 Runner 进入退出清理；异常停机后，仅在确认是同一主机上一次系统启动留下的记录、旧 Runner 锁可独占且端点已失效时，才记录遗失并允许新建 Runner。整机重启不能恢复原来的交互会话。同一次系统启动里遇到连接异常，仍不自动替换无法确认的 Runner。

已受影响的 0.1.0 节点没有记录系统启动身份，不能只靠重载或换 Worker 自动迁移。安排独立终端维护窗口，确认旧会话都已结束或不再需要，再使用 Linux 单插件离线包：将 TAR.GZ 和同次提供的 `gsm-setup.sh` 放在同一目录，运行 `bash gsm-setup.sh`。先选 **5 → 3 卸载一个插件**，只选 `terminal.pty`；卸载会核对旧 Runner 并保留遗失诊断。再选 **4** 只安装 `terminal.pty` 0.1.1；原本启用的节点再从 **5 → 4** 确认启用并刷新列表。旧 Runner 仍有活动会话或卸载无法确认状态时，先处理提示，不强制跳过，不手删 `owner.json` 或 socket。正常工作的旧版也需要等空闲后完成一次这样的 Runner 换代；仅热更新 Worker 可能会继续接回旧 Runner。

只更新独立终端，不需更新 Agent、Panel 或其它插件。若要回退，确认独立终端没有活动会话后，经相同菜单卸载新版并安装可信的旧包；旧版本不具备跨开机恢复能力。

**2026-12-10 交付：** Linux x86_64（glibc 2.39 或更高），仅包含 `terminal.pty` 0.1.1，Agent 需求不变。配套文件：[单插件离线包](../.gsm-dev/delivery/terminal-pty-linux-0.1.1/gsm-agent-linux-x86_64.tar.gz)，SHA-256 `261be1476d1f0934409b32252e31c1de36718630e46cb8534924246f5e772d05`；[同目录安装入口](../.gsm-dev/delivery/terminal-pty-linux-0.1.1/gsm-setup.sh)，SHA-256 `453059bafe7a4cf6dfe3dec11e956d13a743bf762fd7afc662171158a7bca420`。包内三项载荷和安装入口内嵌程序的摘要已核对。

**验证：已构建交付，未实测。** Linux 26 项局部自动化通过，包括发送 SIGTERM 给独立测试 Runner 并验证同次启动可再起、模拟跨系统启动时归档遗失记录、锁和端点竞争，以及保护旧版记录。Windows 27 项局部测试通过，1 项既有夹具按设计跳过，未构建 Windows 包。未做正式安装、整机重启或在役节点更新；测试与构建在独立目录完成，远端临时构建目录已清理。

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
4. **上传 / 下载**从浏览器直接连接节点公布的地址，同管理端口，不经调试客户端或其他中转传文件。HTTPS 需要浏览器信任实际证书、能访问公布地址；gRPC 指纹验证不能替代浏览器信任。安装器 **7 → 2 网络**可配置受信证书与私钥的绝对路径；Linux 专用 Agent 账户须可读取，别给其他账户或浏览器分享私钥。明文 h2c 节点也能签发明文 HTTP 直连票据；管理与文件正文均未加密、无法验证节点身份，只建议在可信内网或加密隧道使用。模式由节点设置明确选择，失败不会降级或中转。上传默认不覆盖，提交后才成功；下载完成表示节点发送完毕，不代表浏览器已写盘。
5. 下载可为单次填写 KiB/s 或 MiB/s 上限。高级模式用 `FileTransferService/CreateTransfer`，`direction` 为 `TRANSFER_DIRECTION_DOWNLOAD`，可选 `maxBytesPerSecond` 为十进制整数字符串，例如 `"1048576"` 是 1 MiB/s；省略或 `"0"` 不限速。上传不能提供此字段。每次单独领取短期票据，不重复使用；速率不会影响其他传输或管理请求。连接断开后先查询 `GetTransferStatus`；Worker 或授权换代后旧票据可能已不可查，`NOT_FOUND` 不等于写入从未发生。无法确定上传是否已提交时先核对原目标，不直接重放。
6. **离线下载**另需明确安装并启用 `network.egress`。填写任意有效 HTTP(S) 直链和节点侧目标路径，默认不覆盖，可选 SHA-256；不限制 ZIP 等文件扩展名，也不设固定文件大小上限（仍受节点磁盘空间、系统权限、网络和可用资源影响）。例如 `https://devlab.itlibra.com/files/zip/zip-10mb.zip` 可作为普通下载源。目标已经是普通文件或普通硬链接目录项时，勾选覆盖会原子替换指定路径；硬链接的其他名称仍保留原内容。目录、符号链接/重解析点和特殊文件不是普通下载文件目标，不能用覆盖选项替换。离开网页不会取消。按原任务 ID 查询和取消；若提交回执丢失，按 `file.manager`、`file.offline.download`、原 `requestId` 查回。高级入口是 `PluginService/Invoke` 的 `file.offline.submit`，`input` 字段为 `url`、`path`、可选 `overwrite`、`sha256`。不要将含签名的源 URL 写入日志或共享截图。状态显示取消已请求并不表示已取消；发布已不可撤回时按实情结束，不反删目标。联网提供方不就绪不影响浏览、编辑、归档和浏览器直传。

**维护离线任务。** 已绑定任务时，文件插件会在执行收尾或后续提交的有限扫描中，按原任务终态清除输入记录里的完整 URL。若提交回执无法确认、输入记录未能绑定任务，当前不会自动删除它；先按原提交键对账，不直接重发、手删输入记录或修改任务库。状态目录的备份仍按含凭据数据保护。

**更新与回退。** Linux 存量节点从同目录入口 **4** 更新 `file.manager` 时，兼容的已授权执行器经核验后原地保留，不撤销授权、换根或重启执行器。归档中的执行器供首装或未授权节点发布；不同摘要不等于协议变更。无法核验原授权，或候选执行器版本不支持复用时，安装器在切换前停止本次选择；可取消勾选 `file.manager`，只更新其他组件。开发菜单 **2 → 2 指定插件**可以明确补装；再从 **3 → 4 启用已安装的插件**确认，Linux 需同样授权。已有开发节点保留原插件选择。停写并核对原任务结果后再切换授权或升级；旧代次的票据和排队任务不得在新根执行。回退旧 Agent 前收尾任务、禁用文件插件，Linux 用新版安装入口先撤销专用授权；若目标版本预检仍拒绝不兼容清单，从同一菜单卸载该插件后再重试，不手工覆盖可执行文件。卸载保留业务文件，不手工删除任务库。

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

`file.manager` `0.2.0` 在 Agent `0.7.0` / API `1.6` 上额外提供内部 `file.manager.fs` v1。用同目录入口 **4 安装 / 更新组件** 只选 `file.manager`，按原方式启用；升级保留启用状态及 Linux 文件授权。它仍是可选插件，不影响没有文件依赖的 Worker。原有文件管理页面、公开 gRPC 和浏览器 HTTP(S) 直连均沿用同一能力。

- 在 Rust 消费插件中依赖 [`gsm-file-sdk`](../crates/file-sdk/Cargo.toml)，用 `Hooks::with_bridge_imports(vec![gsm_file_sdk::import()])` 声明契约。只有整个插件都依赖文件管理时才在清单声明对 `file.manager` 的版本依赖（首个支持该契约的版本是 `0.2.0`）；否则只在需要文件的动作处理 `missing`、`disabled`、`notReady`、`incompatible` 等错误，不用 Shell 或本机文件 API 绕过。
- 用 `FileClient::new(context.bridge.clone())` 查询授权代次、分页列目录、读元数据、建目录、移动或删除单项。Linux 路径按授权根解释，Windows 用实际绝对路径。Windows OS 拒绝、Linux 越界及版本冲突按实际原因返回。该 SDK 用于代用户操作节点宿主文件，不用于插件自己的日志和状态，不直接访问 Linux 文件执行器。
- 在提交时绑定 `generation`；递归删除还需由消费方确认并绑定 `stat` 返回的 `identity`。在已领取的持久任务内调用 `FileClient::for_task(&context)`，再执行复制、递归删除或流式读写。`next_chunk()` 读到成功关闭才确认读取完整；`write_chunk` 每块最多 64 KiB，写入必须显式 `commit()` 或 `abort()`。默认选 `CreateNew`；只有明确允许覆盖时用 `Replace` 或 `IfRevision`。暂停供数时可监听 `FileWriter::interrupted()`，可参考[独立验收 Worker](../tools/file-probe/src/transfer.rs)。
- 请求取消不等于已取消：已确认中止且未发布后再确认取消；递归删除若已删一部分会报告已删除的数量，不宣称回滚。文件 Worker 换代、授权变动或提交回执丢失时，先按原任务 ID 和目标核对，不自动重放。回退至 `file.manager` `0.1.0` 后，旧公开操作可继续用，新消费端会明确报告契约不兼容。

真实节点验证可使用[隔离验收测试](../crates/agent/tests/file_bridge.rs)，它通过 TLS `Invoke` 和 `TaskService` 调用独立 Worker，并核对宿主文件。验收探针不在默认发行清单中。涉及重载的用例只运行在核对了节点标识的独立节点上；同一验收目录的用例应串行运行（`--test-threads=1`）。

- **Windows 正式更新包：** [ZIP](../.gsm-dev/delivery/r4c-windows/gsm-agent-windows-x86_64.zip) 与 [安装入口](../.gsm-dev/delivery/r4c-windows/gsm-setup.exe) 放在同一目录。ZIP SHA-256 `fcc1086f10531ffbbeade77db7dae40729d90986d508fa262474653ebb9c1054`，入口 SHA-256 `3866e0ab21249f01aa86364f7f229202caf6be21e8328ba51c67956136c48a93`。正式入口首装隔离 Agent 后按需补装，缺失、禁用、回退旧版不兼容及恢复后就绪均通过；旧版的公开列目录仍可用。最终单插件包从正式入口热更后，真实文件操作和在途重载用例均通过（2/2）。写入 2 MiB + 17 B 的宿主摘要与读回一致，冲突和取消未覆盖原内容；重载时原任务状态为 `OUTCOME_UNKNOWN`，未发布目标或留下暂存，独立消费者和 Agent 未重启，新任务正常。正式测试节点从同一入口卸载，测试端口和安装登记已恢复。
- **Linux 正式更新包：** [TAR.GZ](../.gsm-dev/delivery/r4c-linux/gsm-agent-linux-x86_64.tar.gz) 与 [安装入口](../.gsm-dev/delivery/r4c-linux/gsm-setup.sh) 放在同一目录。包 SHA-256 `5626821ef32eee4e6234a1bf390d64263aef0ae73727135076c622c781314cc6`，入口 SHA-256 `b679a281979af7d8aea74af12932007540a721333133043ea70c03ae3e3bad45`。指定测试机的隔离 Ubuntu 24.04/systemd 客体从同目录入口首装 Agent `0.7.0`、补装文件插件并完成实际授权。初轮缺失、禁用各 1/1；最终单插件包正常读写及在途取消 1/1、在途重载 1/1。授权根外链接被拒绝，旧写流未发布也无暂存，独立消费者继续运行，新写入成功。测试容器、授权和远端临时目录已清理。
- **Windows 开发入口：** 在独立工作区用开发菜单 **2 → 2** 补装两个插件，确认初始禁用；用 **3 → 4** 分别启用，再启动开发 Agent 和调试客户端。真实 TLS 文件桥接和在途重载通过（2/2），过程未改变该次 Agent 启动标识。通过开发菜单停止，测试目录已清理，原开发节点仍在运行。
- **验证边界：** Linux 开发菜单、主动换根及 R4b 旧包回退尚未在本轮复验；Windows、Linux 的在途重载发生在提交前，未强制丢失原子发布完成后的回执。Windows 工作区 `cargo test --workspace --locked --offline` 已通过。原浏览器入口未修改，本轮不重新签收 R4b 浏览器矩阵。

### R4d 文件直连与覆盖修复（2026-12-06，负责人已确认验收）

- **明文直连设置：**安装入口 **7 → 2 网络设置 → 2 HTTP（明文直连）**。节点的管理 gRPC 使用 h2c，浏览器文件上传/下载使用同一监听地址上的 HTTP/1.1。浏览器正文仍直接连接节点；没有 HTTPS 时不会自动改 HTTP，也不会经客户端或面板中转。HTTP 会明文传送令牌、管理数据和文件内容，并且不验证节点身份；只用于可信内网或加密隧道。连接 HTTP 节点时，文件管理页会显示明文提示。切回 HTTPS 后仍须让浏览器信任节点证书；客户端指纹不能替代浏览器证书信任。
- **离线下载：**接受有效 HTTP(S) 直链，不按扩展名限制，也没有固定文件大小上限。节点的实际磁盘空间、OS 权限、Linux 文件授权根和网络可用性仍适用。勾选“覆盖已有文件”时，可原子替换目标路径上的普通文件或普通硬链接目录项；同一 inode 的其他链接名称仍保留旧内容。目录和符号链接不能作为替换目标。
- **自动化验证：**Windows 文件访问 3/3、节点 HTTP/HTTPS 文件监听 1/1、客户端 16/17（1 项专用浏览器夹具按设计忽略）、安装器 15/16（1 项子进程夹具按设计忽略）、浏览器文件协议 6/6。节点监听覆盖 TLS 同端口、明文 HTTP/1.1 直连、跨域预检、明文模式下 HTTP/1.1 管理 RPC 拒绝与 h2c 管理 RPC成功。规定 Linux 测试机上，硬链接目录项覆盖与保留其它链接内容 1/1，节点监听集成 1/1；覆盖测试也确认目录及符号链接仍拒绝。`git diff --check`、本轮 Rust 格式检查及网页模块语法检查通过。
- **Windows 开发入口与浏览器：**通过开发菜单 **3 → 5 → 2** 启用明文，**2 → 3 仅框架**应用 Agent 更新，再通过 **1** 按源码更新客户端；原节点标识和插件选择保留。Agent 在 `file.manager` 唯一就绪时公布 `/gsm.agent.v1.FileTransferService`，文件页恢复上传和逐文件下载选项。用实际 Chrome 文件页把公网示例 ZIP 离线保存到隔离目录，再勾选覆盖同一路径上的普通硬链接；两条任务均显示“已完成”，其他链接仍保留旧数据。随后用浏览器的下载 Worker 保存相同 ZIP：观察到浏览器向 Agent 监听端口发起 HTTP `GET`，直接返回 `200` 和 `10,485,760` 字节，调试客户端服务未转发正文。公网独立下载、节点文件和浏览器落盘 SHA-256 一致：`f2d8f3d7b19ef70ffa37cbf7cbb2fad113d339d014f9bc8f7f00768db7ad208c`。未修改已有业务文件。隔离节点、测试目录和 Playwright 测试浏览器均已清理；开发节点和调试客户端保持运行，离线任务回执按正常规则保留。
- **能力回归与正式边界：**Windows Agent 单元测试 29/29，真实隔离 Agent 在 HTTP 与 HTTPS 下均公布文件传输服务、签发与节点协议和地址一致的票据（2/2）。用于开发环境的 Agent 构建 SHA-256 为 `36d4db86bc38a1e8fdeaef4a44e571e2f65b859f59dec2882002ad667ad90361`，客户端构建为 `4896c0148020c4be8c2242ee15c7ed52fdfe596cc7ebda2cfad5b71cc120f1ed`。上述摘要对应开发构建，不是最终发行包。负责人随后确认 R4d 已验收；最终包摘要与 Linux/跨主机的具体回执未补录，现有实测证据保持原样。

<a id="network-egress"></a>

## 插件出站联网与传输 SDK（R4a）

`network.egress` 是节点内部的可选 Go Worker，供其他插件发送网络请求，不是公开代理，也不是浏览器直传文件入口。目标为 Windows、Linux x86_64；需要 Agent `0.6.0` 或兼容版本。已提供通过双平台验收的[离线候选包](#network-egress-verification)，尚未公开发布。

1. 将同平台离线包和同次构建的安装入口放在一起。在新套件首装中，兼容的 `network.egress` 默认勾选，可按空格取消；已有安装从 **4 安装 / 更新组件** 手动补装，不需要重选其他组件。如该插件处于禁用状态，从 **5 管理插件 → 4 启用插件**启用。确认就绪后，从依赖它的业务插件执行对应功能；没有单独的联网调试代理菜单。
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

- **编译缓存**：源码入口、菜单打包和仅打包模式共用 Cargo 的工作区缓存（默认 `target`，也支持 `CARGO_TARGET_DIR`），`--package-only` 指定的输出目录不再单独建 Cargo 缓存。原生发布构建统一使用 `--release --target host-tuple`；不同 target、profile 或 feature 组合仍可能各有产物。请勿在菜单打包时对同一目标并行执行手工发布构建或清缓存。
- **日常调试**：`cargo build` / `cargo test` 默认保留文件及行号，不落盘保存增量编译状态；未变化的 crate 仍由 Cargo 复用。需要完整符号和增量时，可在当前终端设 `CARGO_PROFILE_DEV_DEBUG=2`、`CARGO_INCREMENTAL=1`。打开增量可缩短频繁编辑的编译时间，但会增加占用。旧缓存不会被脚本自动删除；维护时只清已核对的编译目录，不要把 `target` 下手工保留的发行文件一起清掉。

**开发菜单自动签名。** 首次构建所需组件、菜单 **2** 打包，以及主仓菜单 **8** 的面板或合包会自动签名。同一构建的组件和安装入口使用相同的发行公钥；应用本地更新和安装仍按原规则核对签名及载荷。菜单仍询问是否将包应用到当前工作区。

- 已有所有者私钥时优先复用；没有指定发行公钥且找不到现有私钥时，自动生成并复用一把 Ed25519 开发密钥。默认用户数据目录为 Windows 的 `%LOCALAPPDATA%`，Linux 的 `$XDG_DATA_HOME`（未指定绝对路径时用 `$HOME/.local/share`）；所有者私钥位于其下的 `GSManager-Owner-Signing/owner-release.pk8`，自动生成的私钥位于 `GSManager-Dev-Signing/dev-release.pk8`。私钥不进入仓库或安装包；如需跨机器沿用同一开发签名，请安全备份，而不是删除后重新生成。
- 如果明确设置了 `GSM_RELEASE_PUBLIC_KEY_HEX`，但缺少对应私钥，或私钥损坏、不匹配，构建会报错而不换钥。要继续沿用原有发行信任，应恢复原密钥；仅做独立开发可取消显式发行公钥配置后重试。生成的开发密钥不会被已有不同公钥的面板或节点自动信任，不要用它为正式部署发布更新。
- `--package-only`、`--require-signature` 和 `--sign-package` 的显式发布 / 离线签名流程不变，不自动生成密钥。需要显式设置 `GSM_RELEASE_SIGNING_KEY` 时，建议直接运行已编译的启动器，让私钥路径只传给签名工具，不传给源码脚本用于编译启动器的 Cargo 阶段。

- `1`：启动 Agent，等真实节点就绪后启动/打开调试客户端并跟随日志。只有客户端每次按当前源码增量构建；未变化复用，变化只换客户端并保留网页端口，不自动升级 Agent 或插件。Ctrl+C 离开日志视图，不会停会话。
- `2`：选择全部、指定插件或仅框架。构建成功会输出当前平台的离线包和同目录安装入口。归档和入口完全相同时复用同一发行目录；不同内容另存，旧 `r1-*` 目录、已选载荷和验收资料不自动删除。只构建交付时，在“是否应用到当前开发环境？”处回车选 `N`，保留两件文件，不应用到当前节点。相同摘要目录若损坏，工具不会覆盖或应用；先核对节点所选路径，保留旧目录，可另指定输出目录重新构建。明确需要应用时核对组件和摘要再确认；更新保留已有启用选择，没启动的 Agent 不因为应用更新而启动。可以开第二个终端操作。
- `3`：查看实际状态、附着日志或停止本工作区的会话。首次开发会话不默认装入两个示例，手动装后可按需启用。要显式使用明文直连，选 **3 → 5 设置 HTTP / HTTPS 管理与文件传输 → 2 HTTP（明文）**并确认。已运行的开发 Agent 会重启但保留节点身份与插件选择；未运行则下次启动生效。客户端网页地址不变，切换后在网页点 **重新连接**。用 **3 → 5 → 1** 切回默认 HTTPS。HTTP 只用于可信内网或加密隧道。
- `4`：**一键关闭所有 GSM 进程（本工作区）**。确认后停止当前工作区的开发 Agent、Worker、空闲 Runner、调试客户端及 Linux 文件执行器，不触及其他工作区或正式安装。已有活动原生实例或 PTY 时先结束对应运行。Linux 有文件授权时按提示授权 systemd 暂停执行器；下次从 `1` 启动时恢复原授权的监听，不需要重新选目录。旧开发 Agent 若不支持全停，从 `2 → 3 仅框架` 应用新版后重试；原 `3 → 3` 仍是普通的开发会话停止。
- **已有开发节点补装**：用 `2 → 2 指定插件` 选中 `process.native` 或本平台可用的 `process.docker`，确认应用；补装保持禁用。再用 `3 → 4 启用已安装的插件` 单独启用，在当前客户端刷新能力并尝试实际操作。构建范围“全部”会把插件放进离线包，不替既有节点默认追加新插件。Linux 开发 Runner 直接独立启动，正式 Runner 用同低权限账户的独立 systemd 单元；正式停启不能由开发测试替代。
- **误删开发载荷**：保留 `.gsm-dev`，先核实原节点是否在运行；已停时选 `1` 可重新构建并选用缺失的 Agent/客户端，保留身份、配置和插件。也可选 `2 → 全部/仅框架` 打包并确认应用。只打包插件不会修复丢失的框架；权限错误、类型错误及摘要不符不是丢失。只删压缩包不影响开发启动。

<a id="verification"></a>

## 交付与验证范围

代码变更完成后提供实际编译的安装套件或独立文件。安装套件按目标平台提供同次构建的两件文件：Windows 为 ZIP 和安装 EXE，Linux 为 TAR.GZ 和安装脚本。两件文件放在同一目录，使用[正常安装入口](#install)或[更新菜单](#update)，不手工解压。具体交付以相应版本的文件链接、平台/架构、组件版本或构建标识、SHA-256 与安装/更新说明为准。包内说明是构建时的快照，构建后核对的整包摘要和验证结果见对应交付记录。

- **已构建交付，未实测**：文件已生成并提供，未用该产物运行安装、升级或功能流程。这不代表已验收；编译、包完整性检查、单测或历史结果也不代表本次运行通过。代码交付默认采用这一方式。
- **待验收 / 验收未通过**：本轮明确要求的实测尚未执行、未跑齐或失败。相应记录列出缺少或失败的平台、路径及限制，不能把它们算作通过。
- **实测通过**：仅适用于记录中列出的制品摘要、平台和实测用例。实测仅在本轮明确要求或开发者提前说明必要性和范围时于隔离环境执行；有结果才记录复现入口、实际结果和清理情况。

<a id="linux-ci-file-executor-20261214"></a>

### Linux CI 文件执行器首装修复（2026-12-14）

**Linux 首装文件授权实测通过。** [主仓打包 Action #49260466286](https://github.com/GSManagerXZ/GSManager4/actions/runs/49260466286) 从 `main` 的 `393230d` 手动触发，Linux、Windows x86_64 制品均签名并上传到 Actions，未发布 GitHub Release。Linux 组合包含 Agent `0.8.0`、Panel `0.1.8`、`file.manager` `0.2.0`。

| Linux x86_64 制品 | SHA-256 |
| --- | --- |
| [完整离线包](../target/delivery/gsm-ci-musl-20261214/linux-x86_64/gsmanager-linux-x86_64.tar.gz) | `d535b3612d9d4e7cc05ac5a43283517c023e1bf4df1ee63a6937b9f6eedec80a` |
| [同目录安装脚本](../target/delivery/gsm-ci-musl-20261214/linux-x86_64/gsm-setup.sh) | `ee00d106192d49a06730231b95ab3e3a45c4fd4ef6558d9928ceb8b74ddf097f` |
| [文件管理更新包](../target/delivery/gsm-ci-musl-20261214/linux-x86_64/gsm-plugin-file.manager-0.2.0-linux-x86_64.tar.gz) | `c77e18d4b23d84e683c2fe1a8f7287f17135bc25de74f3f959a72cd73f777e0a` |

首装只把完整包和同批脚本放在同一目录，不解开 TAR.GZ，执行 `sudo bash gsm-setup.sh`，保留「节点文件管理」勾选并确认授权目录。若旧包已回退但面板仍在，可用新包进入「从离线包安装 / 更新组件」，选 Agent 和所需插件，保留原面板；已有 Agent 按[文件管理](#file-manager)的存量授权步骤操作。不需要安装 musl 加载器、关闭隔离或覆盖现有执行器。若暂不需要文件管理，可以取消勾选，只安装其他组件。

- **原因和构建核对：** Ubuntu 22.04 的 `musl-gcc` 为 Rust 的静态 PIE 写入了 `PT_INTERP=/lib/ld-musl-x86_64.so.1`。恢复 Rust 默认 musl 链接后仍是静态 PIE；CI 上传前从最终签名全包及文件管理更新包提取执行器，检查 x86-64 ELF 无 `PT_INTERP`、无 `DT_NEEDED` 且两份载荷一致。门禁回归放行正确静态 PIE，拒绝动态 ELF、执行器缺失和两份载荷不一致，也拒绝原报障全包。下载后核对全部 13 项 [Linux 制品摘要](../target/delivery/gsm-ci-musl-20261214/linux-x86_64/SHA256SUMS-linux-x86_64.txt)。
- **真实首装对照：** 在指定测试机的两个独立 Ubuntu 22.04 / systemd 249 客体，分别用原包和上述签名全包的同批入口，经交互终端同机首装 Agent 与面板，保持默认勾选文件管理并确认授权。原包的文件执行器报 `203/EXEC`，Agent 回退，面板仍运行。新包安装完成，Agent、面板、文件执行器服务和 socket 均运行；实际执行器与包内 SHA-256 `33db7c882a25565c05c259f78fa499b6a7cc7fd885832b718c47fc13decc8166` 一致。核对独立 `RootDirectory`、非 root、`NoNewPrivs=1`、能力掩码 `0xb`、`/proc`、`/sys`、`/dev` 不可见或为空，以及 `/data` 的 `nosuid,nodev,noexec`。真实 TLS gRPC 创建、写入并读回授权目录内的文件，指向授权外哨兵的链接被拒，哨兵摘要不变。
- **清理和范围：** 通过同一入口全卸修复版，授权目录中的文件保留；两个客体和远端临时目录均已清理，测试宿主原 Agent 与 Panel 的 PID、运行状态未变。未改演示服务器，未实测存量升级、独立插件包安装或 Windows 安装；[Windows 制品](https://github.com/GSManagerXZ/GSManager4/actions/runs/49260466286/artifacts/16739166728)仅通过 CI 签名打包。

<a id="agent-full-8cf5d98"></a>

### 双平台 Agent 完整离线包（2026-12-14）

从 Agent 提交 `8cf5d98ee571ec60a37efcb5c8ea4bd2c0eb3e3b` 和干净构建缓存重编。两个包都包含 Agent `0.8.0`、调试客户端和本平台兼容插件，不含 Panel；Linux 另含 `process.docker` 和静态文件执行器。使用原所有者签名。旧 Agent 单独安装包及项目专属构建缓存已清理，原运行载荷、共享工具链和含 Panel 的合包保留。

| 平台 | 离线归档及 SHA-256 | 同目录入口及 SHA-256 |
| --- | --- | --- |
| Windows x86_64 | [ZIP](../dist/完整包/windows-x86_64/gsm-agent-windows-x86_64.zip) `e372c927bda32f3fcf08f5ab2a106440e045919cc40afc747c0aa527873e13a9` | [EXE](../dist/完整包/windows-x86_64/gsm-setup.exe) `3bb6d330529acdd2d472e26a6c4f1d9bb8b6a0694b607c3d69340eb8d47e822e` |
| Linux x86_64（glibc ≥ 2.28） | [TAR.GZ](../dist/完整包/linux-x86_64/gsm-agent-linux-x86_64.tar.gz) `b2638f0b25431ebd9332d6e86a9209de760b0f34ea461866d2e4b6c9c32fb465` | [SH](../dist/完整包/linux-x86_64/gsm-setup.sh) `d4b362697b19f82d458020b5d3cac2510236601cd1b868e3189867e195a8c100` |

两个文件放在同一目录，不手工解压。Windows 双击入口，Linux 执行 `bash gsm-setup.sh`。首装按[安装向导](#install)操作；已有节点从[更新菜单](#update)选择组件，更新失败时先查看管理入口报告，不用旧安装包覆盖配置。

**已构建交付，未实测。** 核对两个归档的发行签名、组件清单、全部载荷和安装入口：Windows 12 个组件、27 个载荷；Linux 14 个组件、30 个载荷，并核对脚本内嵌程序、glibc 版本与静态文件执行器。未安装、未升级、未启停服务或运行游戏部署流程。可用[摘要清单](../dist/完整包/SHA256SUMS)核对交付文件。

<a id="dev-auto-sign-install-defaults"></a>

### 开发自动签名与首装默认项（2026-12-14）

构建标识 `dev-auto-sign-install-defaults-20261214`；Agent `0.8.0`，Panel `0.1.8`，开发工具 `0.1.0`，合包清单 v3。离线发行包继续使用原所有者公钥。按[首次安装](#install)使用同平台的归档与入口，两件文件放同一目录，不解压。已有安装使用[更新菜单](#update)手动选择，默认不重选或卸载旧组件；想恢复旧首装选择，直接用空格调整项目，不需要降级。开发自动签名从[开发菜单](#development-menu)生效，也可运行下表中的开发工具并传入 `--workspace <Agent 源码目录>`；如需面板功能再加 `--with-panel`。

| 平台 | 同批签名归档 | 安装入口 | 独立开发工具 |
| --- | --- | --- | --- |
| Windows x86_64 | [ZIP](../target/delivery/dev-auto-sign-install-defaults-20261214/windows/gsmanager-windows-x86_64.zip) `c2fad7c232c5ea7f2196f764a327f21c85d037e433db93d5c06ea455401e163e` | [EXE](../target/delivery/dev-auto-sign-install-defaults-20261214/windows/gsm-setup.exe) `dc3f2fc03bf48fe9b641b990dc84abbdd41b0546d99ec31ae3b0b61f76731e70` | [gsm-dev-run](../target/delivery/dev-auto-sign-install-defaults-20261214/tools/gsm-dev-run-windows-x86_64.exe) `3c0db2351ef38031bc28877ea863ae935ea57ca8945d286fe6f924e876ccf2c3` |
| Linux x86_64（glibc ≥ 2.28） | [TAR.GZ](../target/delivery/dev-auto-sign-install-defaults-20261214/linux/gsmanager-linux-x86_64.tar.gz) `020bfb23ec39588da8a142b4ab69128231af971ccaaf75dc47c3ec223442972f` | [SH](../target/delivery/dev-auto-sign-install-defaults-20261214/linux/gsm-setup.sh) `dce393d6290f5503ee76625b0e06fa68f32e60e5072a56485974b6fab293927d` | [gsm-dev-run](../target/delivery/dev-auto-sign-install-defaults-20261214/tools/gsm-dev-run-linux-x86_64) `6471e3c2cecbfec9667d6c18088de51961cae69837462931e8ff56213fe56207` |

- **构建与核对：** Rust 和 Go 独立核对两份归档的原所有者签名、清单和全部载荷（Windows 13 个组件、28 个载荷；Linux 15 个组件、31 个载荷），确认插件预选元数据。Linux 核对入口脚本、同批内嵌 ELF、glibc 版本及静态文件执行器；Linux 只使用公钥构建，归档回传本机后签名。
- **自动化：** Windows/Linux 开发工具各 26 项通过，覆盖首建并发、密钥复用、错钥和篡改拒绝、仅打包发布、Panel 公钥注入。安装器 Windows 39 项、Linux 67 项通过（分别 2、4 项既有夹具默认忽略），覆盖首装预选、可选兼容性、存量默认不改及授权门槛；Linux 验包基础回归另有 23 项通过。
- **已构建交付，未实测。** 未执行真实安装、升级、启停服务或文件目录授权，未改动现有节点。独立开发工具首次下载到 Linux 后，如无执行权限可用 `chmod +x` 赋予权限。

<a id="steam-branches"></a>

### Steam 公开分支候选（`steam.deployment` 0.1.8 / `process.docker` 0.2.13，2026-12-14）

**源码候选：未构建发行包，未实测。** 分支 `feat/steam-public-branches` 已对齐 `origin/main` `8d761a8`，`process.docker` 在上游 0.2.12 之上递增为 0.2.13，`steam.deployment` 为 0.1.8；发行清单、`Cargo.toml` 与 `Cargo.lock` 一致。本版还没有安装包，不要用旧包代替：复审通过后从[开发菜单](#development-menu) `2 → 指定插件` 构建 Windows x86_64 与 Linux x86_64 的插件更新包及同目录入口，再在这里补文件链接、SHA-256 和构建标识。用户路径与回退见[Steam 公开分支](#steam-deployment)。

- **构建与静态核对（Linux x86_64 开发机）：** `git diff --check`、本功能 13 个 Rust 文件的格式检查、`cargo check --target x86_64-pc-windows-msvc --tests -p gsm-plugin-steam-deployment` 通过。
- **局部自动化：** `gsm-steam-maintenance` 6 项；`gsm-plugin-steam-deployment` 单测 71 项、认证桥接 1 项、分支桥接 11 项；`gsm-plugin-process-docker` 80 项（跳过 `direct_kill_does_not_target_a_replaced_run`）；`gsm-agent -- --test-threads=1` 单测 47 项，均通过。覆盖分支名校验、匿名查询与控制台折行、断流和取消后的停机确认、两阶段清理、损坏与非法编码的安装清单，以及准备线程收尾后调用方被丢弃时的清理交接。
- **变基前的验证记录（基线 `6adc770`）：** `gsm-plugin-process-docker` 单测 78 项、文档测试 1 项通过，`reconcile::tests_stop_command::direct_kill_does_not_target_a_replaced_run` 失败：它期望的错误文案不在生产代码中，在未改动的 `9c989f7` 和上游 `6adc770` 上同样失败。打包工具 `gsm-dev-run` 单测 18 项通过，`release::tests::plugin_packaging_round_trips_verified_metadata` 失败：上游新增的 `minecraft.deployment` 只支持 x86_64，但该测试的仅 x86_64 名单没有它，上游 `6adc770` 上同样失败。这两项都与本功能的改动无关，本轮未修。安装器 `gsm-setup` 单测 65 项通过。`gsm-agent` 的 10 项正式包验收用例、`gsm-setup` 的 4 项和 1 项需要真实 SteamCMD 的 Soldat 用例是既有 ignore，未运行。
- **未实测：** 没有运行真实 SteamCMD、Docker helper 或任何节点，没有安装或启停服务；Windows 只做了交叉编译检查。

<a id="plugin-config-verification"></a>

### 插件配置编辑（Agent 0.8.0 / API 1.8）

从[插件配置](#plugin-configuration)进入功能。ZIP 或 TAR.GZ 和同平台入口放在同一目录，通过安装入口安装，或从更新菜单选择 Agent 与调试客户端；原有配置及插件选择保留，现有插件不用重新打包。包内说明是构建时快照，整包摘要以此处为准。

| 平台 | 离线包及 SHA-256 | 同目录入口及 SHA-256 |
| --- | --- | --- |
| Windows x86_64 | [ZIP](../target/delivery/plugin-config/windows/gsm-agent-windows-x86_64.zip) `709019e60d8a814f19ca8a4e9364785cb19dd3d973902e9decf7a801cf3e1d59` | [安装 EXE](../target/delivery/plugin-config/windows/gsm-setup.exe) `c4c8352b9e3559291caefe4a308bee6ad46551b4ae682d0ae439e7788d5c15fe` |
| Linux x86_64 | [TAR.GZ](../target/delivery/plugin-config/linux/gsm-agent-linux-x86_64.tar.gz) `0abf088794d0a662f421762ddd1995c8f8b7666e677389a92fe66fd7960edf37` | [安装脚本](../target/delivery/plugin-config/linux/gsm-setup.sh) `e6e7eba28ec9acfcc2531a48334ad2b21364fbaab4d93d7fbcc213c7b483ae47` |

- **构建与自动化：** Windows 离线包清单 v2，8 个组件、19 项载荷摘要一致，安装器为 x86_64 PE。Agent、节点 API、调试客户端、插件 SDK 及原生进程的 Rust 测试合计 135 项通过（7 个需手动启动或由测试派生的既有夹具未直接运行）；客户端 JavaScript 测试 23 项通过。覆盖保真、版本冲突、失效候选回退、事务记录恢复、禁用保存、鉴权及客户端正文保护。
- **Windows 隔离实测：** 从上述 ZIP 提取最终 Agent、调试客户端和 `demo.identity`，用临时状态和默认 TLS 回环节点，从 Chrome 的插件管理打开表单并保存中文标签；业务回读与磁盘一致，Worker ID、代次不变。第二个标签页先保存后，旧草稿被拒绝且保留，读取现值不会自动覆盖。高级读取不进入历史或复制，高级无效配置的 `RESTORED` 显示为失败；禁用项只保存。检查了桌面和 390 px 视口下的表单布局。逐一检查 4 份隔离日志，未发现配置测试标记。已结束隔离进程和浏览器、清理临时状态；未运行正式安装或更新菜单。
- **Linux 隔离实测：** 从上述 TAR.GZ 解出最终制品并核对载荷摘要。在约定测试机的隔离目录用最终 Agent、调试客户端和 `process.docker` 走真实 TLS gRPC。旧版本保存得到 `FAILED_PRECONDITION`，文件未改；正确版本提交相对套接字路径后，Worker 拒绝并返回 `RESTORED`，旧文件逐字恢复，Worker 从代次 1 恢复为就绪代次 3，回读版本随之更新，无未决恢复记录。错误和 Agent、客户端日志未发现测试候选值。基线指向隔离目录内不存在的绝对套接字；未启动或接触 Docker Engine、容器或在役服务，也未运行正式安装器。隔离进程、端口及远端工作目录均已清理。

<a id="build-cache-verification"></a>

### 构建缓存优化（2026-12-07）

Agent `0.8.0`，离线包清单 v2；两件文件放在同一目录，通过正常安装入口或其更新菜单使用。**构建与打包验证通过；未实测正式安装、升级、启停或业务流程。** 源码构建优化从开发入口生效，不需要安装下面的包。

| 平台 | 离线包及 SHA-256 | 同目录入口及 SHA-256 |
| --- | --- | --- |
| Windows x86_64 | [ZIP](../target/delivery/build-cache-20261207/windows/gsm-agent-windows-x86_64.zip) `d9902b752eb26ddc3ad93ea22d9b4f0f1dc9e13d4845bcffc69ada43b276f97f` | [EXE](../target/delivery/build-cache-20261207/windows/gsm-setup.exe) `62b850f420125359cb65981b34590d1c0f479dbd919f6e3c5cb98f5c610eefce` |
| Linux x86_64 | [TAR.GZ](../target/delivery/build-cache-20261207/linux/gsm-agent-linux-x86_64.tar.gz) `93bcd450f77e50d7c78843c729ae86b22ec59a12f03efafecb441b9a4d5d0e2d` | [安装脚本](../target/delivery/build-cache-20261207/linux/gsm-setup.sh) `d86cd9ea1cb015524573f0c2322a7f36105980468bdbb93dc1a082e95232b26f` |

- 本机 Windows、Linux 开发机 `192.168.10.66` 各在独立源码副本通过 `pwsh -File dev.ps1` / `sh dev.sh` 两次选择 **2 → 1 → N**，退出菜单。两端第二次没有重新编译 Rust crate，且各自只留下同一个发行目录；没有额外的 `.gsm-dev/target` 或 `.gsm-dev/launcher-target`，`--package-only` 的独立输出也没有额外的 Cargo 缓存。Linux 额外核对了 Cargo 指纹日志，确认启动器的包元数据和 `OUT_DIR` 不再使下游依赖反复失效。这里的命中针对源码、工具链、配置及选装组合都不变的构建。
- 两端各 18 项开发工具局部测试通过，覆盖同内容复用、不同内容并存、旧目录保留、损坏目录拒绝复用、归档时间戳与执行权限；默认调试构建没有保存增量状态。出包后逐项比对清单内文件摘要（Windows 19 项，Linux 22 项），核对 Windows 安装器架构和 Linux 安装脚本内嵌载荷摘要。已删除两端隔离测试目录，未把包应用到开发或正式节点；未启动或停止服务，也未自动移除不同内容的发行包。

**GSM 进程全停：** 本次仅构建交付包，未运行 Windows 或 Linux 的安装、启动或停机实测；下方历史验证不涵盖新增全停路径。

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

<a id="r5-resources-and-maintenance"></a>

### R5 实例资源与节点包维护（验收中）

- **实时资源：**连接节点后，在调试客户端的“实例”选择正在运行的 Docker 或普通原生进程，再开始资源订阅。CPU `100%` 表示一个逻辑核；首次缺少计数差值时不显示为 `0%`。内存注明 Docker/cgroup 计费口径或 Windows 已核对的进程树私有提交量，不能直接等同于常驻内存。Docker 的网络、磁盘数据为累计计数；Windows 统计活动进程，Linux pids 统计内核任务，可能包含线程。停止订阅、关闭页面或控制连接断开不停止实例；再次订阅仍需选择正确的运行代次。
- **启动限额：**在实例配置中可选填 CPU（毫核）、内存（字节）、任务数；留空不设置。仅在下一次创建或启动应用，不在线改限，不改变正在运行的实例。Docker、Windows Job 和 Linux cgroup 对最小值、内存页对齐和 CPU 可表示精度的要求不同；Windows CPU 硬上限按系统精度向下取整，实际不会高于显示的已应用配置。无法确认上限会给出真实错误而不以无限额启动。内存上限不另外承诺限制 swap。PTY 不提供本轮资源限额。Linux 正式节点在启用普通进程插件后可在 **9 → 3 普通进程资源委派** 核对或更新配置；如仍是旧 Runner，先排空实例再重载插件，不强停已有运行。cgroup 委派用于正常进程资源控制，不是针对同一运行账户恶意程序的安全隔离。
- **区分 Docker 运行限额和保存配置：**更新 Docker 插件和调试客户端后，选择运行中实例或点 **刷新实例**，详情直接显示 Docker Inspect 最近报告的当前运行限额，无需开始资源订阅；「下次启动的资源限额」表单显示待保存配置。编辑后点 **保存配置**，在可停机时点 **重启** 才会应用变更。Docker 未报告某项不代表宿主没有默认上限。诊断本次问题时，只读核对了已有容器：`NanoCpus=1000000000` 对应 `cpu.max=100000 100000`，`Memory=10485760` 对应 `memory.max=10485760`，原 1 核与 10 MiB 上限已经设置。本次未运行修复后的程序或浏览器实测。
- **客户端包维护：**在“节点包维护”选择本平台完整包或独立插件包，点 **上传并更新**。不需要发行签名、公钥或二次确认，仍使用当前节点的管理认证。浏览器按节点配置直传，支持显式启用的 HTTP，也支持 HTTPS（浏览器须实际信任证书），失败不自动从 HTTPS 降级。完整包先处理 Agent，再用同一归档更新可远程应用的插件；调试客户端等本机组件不由远程节点安装。保持页面打开，Agent 重启时连接会短暂中断，浏览器查原任务而不重发；中途关闭页面时，已受理的任务不撤销，尚未提交的后续阶段不会执行。按组件手动操作可用“分步维护”或高级模式。
- **存量节点迁移：**若现有节点还要求发行公钥，从免签名版同目录离线入口 **4** 更新 `gsm-agent` 和所用的调试客户端，再从 **9 → 4** 部署或升级独立更新执行器。只更新客户端不会改变节点策略。执行器随新节点首装，存量开发节点可远程热换插件；没有正式安装的执行器时，仍经开发菜单更新 Agent 本体。不能在线赋予新的宿主权限；需补齐时用本机入口。远程更新需要本机恢复时走同一入口的 **8**。
- **验收对象：**Agent `0.8.0` / API `1.7`，`process.docker` `0.2.0`、`process.native` `0.3.0`。采用真实统一安装入口、隔离节点和独立验收密钥，未对外发布。Windows 候选 ZIP `d5f0ff6f24b82f3a5655268ef38068e0f14fed983ab9275ff3cd377433e2bb77`；Linux 候选 TAR.GZ `e1d4e8a3d1d3202a2641226adba5398df80f0ab1f33b98506ada532c4f97e44e`。使用[隔离验收驱动](../crates/agent/tests/r5_release.rs)时，连接地址须为非默认端口的环回地址、明确指定节点 ID；正式候选照常使用安装后的配置，不依赖驱动环境变量。
- **Linux 资源与连续性：**指定测试机的独立 systemd 客体中，Docker Engine 29.9/cgroup v2 在 `500 mCPU / 64 MiB / 24` 下实际回传 `52.41%`、约 `893 kB`、`3` 个任务；后续在同一受管容器有负载时远程更新 Agent，回传 `52.62%` 并用相同 `run_id`、容器 ID 与启动时间接回。普通进程先验证无委派不接受限额，再按 **9 → 3** 核对配置及 **3** 原位重载，使空闲旧 Runner 协作换代；最终候选再次实测 `49.89%`、`565248` 字节、`3` 个任务和同一组限额。取消订阅不停止运行、请求其他运行代次不返回当前样本。
- **包维护与回退：**Windows 隔离 Chrome 经安装版调试客户端直接向节点 HTTPS PUT `23,001,362` 字节，预览校验签名，只应用未安装的 `demo.identity`，原 `boot_id`、其他插件和启用状态不变。真实单插件包热换 `demo.echo` 不重启 Agent；同 Agent 构建重选无重启。两端均用真实签名候选完成独立执行器自动切换，原节点身份和原任务可重连查询。签名正确但不能启动的隔离候选在两端实测自动回退：Windows 核对原构建摘要；Linux 核对普通进程原 PID、启动时间与运行代次继续，并再次读到原限额。Linux 另实测拒绝无签包且原节点不重启。
- **尚未验收：**Windows 空 Job 的三项限额设置及内核读回已通过，当前账户、计划任务和桌面启动仍处于外部 Job，正式 Runner 拒绝无法安全脱离的启动；尚需独立 Windows 环境跑[父子负载](../crates/agent/tests/fixtures/resource_probe.rs)。隔离浏览器已覆盖标准与高级资源推送、取消及包上传断线对账；Linux 正式节点资源和包操作用真实 gRPC 驱动，未重验 Linux 节点的浏览器操作。独立源码开发节点未完成 Linux 委派和远程 Agent 自更新的同等路径验证。Windows 全工作区测试、浏览器协议 18 项，以及 Linux 定向 Agent、Docker、普通进程和安装器测试通过；不把源码状态或验收密钥包当正式发行。
- **清理：**两端用同一安装入口执行全卸。Linux 的 Docker 所有者预检和退役仅复用节点已授权的 Docker 附加组（通过 `setpriv`，不改变账户组或 socket），验证两套隔离节点的 Agent、Runner 和包更新器 systemd 登记已移除。隔离来宾、独立 Engine、两端测试目录及密钥清理；既有节点和游戏实例未更新。
- **本地离线构建复验（2026-12-06）：**[Linux x86_64 离线包](../.gsm-dev/delivery/r5-linux-0.8.0/gsm-agent-linux-x86_64.tar.gz)与[同目录安装入口](../.gsm-dev/delivery/r5-linux-0.8.0/gsm-setup.sh)，分别为 SHA-256 `e8e43f37147c7d7961bdcb9e66a6613e265e460902b06b69927a66466ef1de7e` 和 `9ee4f41765bdaf911429becf876d9c87d63500912f5afe06b1d68ef45e3db910`。归档 10 个组件、22 个载荷摘要一致；本构建需要 glibc 2.39。在指定测试机的独立 Ubuntu 24.04/systemd 客体，从最终文件完成默认离线首装、TLS gRPC、菜单启用 `terminal.pty`，创建 `84×26` 的真实 PTY、读到退出码 `17`，热重载后仍能查询原会话，Agent 未重启。读取包策略成功，无发行信任时上传按预期拒绝。本包无发行签名，仅用于离线安装或更新；本次未重验 Docker 负载及文件管理授权。全卸后核对服务与程序已移除，移除测试客体和远端工作目录，宿主原服务未变化。
- **Linux 存量授权升级修订（2026-12-06）：**已授权节点请用[修订离线包](../.gsm-dev/delivery/r5-linux-0.8.0-file-upgrade/gsm-agent-linux-x86_64.tar.gz)和[修订安装入口](../.gsm-dev/delivery/r5-linux-0.8.0-file-upgrade/gsm-setup.sh)这一对，替代上面的初版离线构建。SHA-256 分别为 `e81e37c177a8d1de0cf2bfbb18f5d9e96decd5a126a2ad1c31a236f9e5fc2dbf` 和 `e7767c85e3a6f1438d0f645f83bcf4671990faa2b4a1d5480670d7f366d3bd7d`。指定机上的隔离 Ubuntu 24.04/systemd 节点先用 R4b 包安装并授权；原 0.8.0 入口复现摘要不同触发回退。修订入口从菜单 **4** 同时选 Agent、客户端与文件插件，实测 Agent `0.7.0 → 0.8.0`、`file.manager` `0.1.0 → 0.2.0`；原节点身份、授权根、授权代次、执行器 PID/摘要、未选插件和业务文件属主/权限均保留，升级前后真实 TLS gRPC 均读取 `root:root 0600` 文件。不同摘要且不兼容的候选在重启 Agent 前拒绝；另一隔离节点验证首装实际使用包内执行器。两套正式卸载和隔离资源清理通过。Linux 安装器测试 38 项通过，Windows 18 项通过、1 项子进程夹具按设计忽略。此离线构建不含发行签名，远程上传仍需要受信发布链。
- **Windows 开发节点排查（2026-12-06）：**仅框架从 `0.7.0` 升至 `0.8.0`，原节点身份不变。真实 `GetPolicy` 返回 1 GiB 上限；无受信公钥的 `BeginUpload` 明确返回 `FAILED_PRECONDITION`。旧 PTY Runner 的遗失经只读检查和显式退役确认，已保留遗失诊断。当前 Agent 位于 Windows Job，独立 Runner 启动被系统以 `os error 5` 拒绝，插件保持禁用；不算 Windows PTY 恢复验收。PTY 生命周期定向测试 2 项通过。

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
