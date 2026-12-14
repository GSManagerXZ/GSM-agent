# 节点通信契约：gRPC 管理，浏览器直连传输文件

本页是协议约束；[唯一开发文档](../development.md)决定本轮实现哪些能力。[Protobuf 定义](../../proto/gsm/agent/v1/agent.proto)规定方法、字段和流方向。R1 只接通管理协议的最小集合；声明了后续的终端或文件方法，不等于它们已被实现或属于本轮任务。

| 阶段和用途 | 调用方向 | 协议与行为 |
| --- | --- | --- |
| R1 节点和插件 | 面板后端或临时客户端 → Agent | 原生 gRPC + Protobuf。`NodeService/GetNodeInfo`、`NodeService/ListCapabilities`、`PluginService/Invoke`，三个方法都是单次请求、单次响应 |
| 插件生命周期（API 1.1） | 面板后端或临时客户端 → Agent | `PluginManagementService` 的一元 gRPC 方法；仅交换节点本地离线包的元数据、摘要、管理请求和回执 |
| 插件异步任务（API 1.2） | 面板后端或临时客户端 → Agent | `Invoke` 按动作声明入队；`TaskService/GetTask` 与 `CancelTask` 共用管理监听与认证 |
| R3a 原生 PTY，R3b 原生实例与容器终端复用 | 面板后端或临时客户端 ↔ Agent | `TerminalService/Attach` 双向 gRPC 流。向指定运行代次发送输入字节和窗口尺寸，节点返回带序号输出、实际 resize 结果和退出事件。独立的 `LogService/FollowLogs` 留给日志订阅。 |
| R4b 文件管理与传输控制 | 面板后端或临时客户端 → Agent 文件插件 | 列目录、建目录、改名等作为插件动作；`FileTransferService/CreateTransfer`、`GetTransferStatus` 只交换传输任务、地址和状态 |
| R4b 文件内容 | 浏览器或其他下载/上传客户端 ↔ 节点文件插件 | 标准 HTTP(S)：下载 `GET`，上传 `PUT`。默认 HTTPS；管理员明确启用明文 HTTP 时也可直达节点。不经面板或调试客户端转发字节，不另设 gRPC 文件字节流。节点发送正文可按次限速 |
| R4b 离线下载 | 管理客户端 → Agent 文件插件；节点 → HTTP(S) 源站 | 控制通过 `Invoke` 与 `TaskService`；节点经 `network.egress` 拉取，文件插件写入宿主目标。与浏览器直传无关 |

## R1：开发者要接通什么

1. Agent 监听配置的节点地址；每个节点独立，调用方主动拨号。gRPC 默认使用 HTTP/2 + TLS，在每个 RPC 的 metadata 中携带 `authorization: Bearer <节点令牌>`。节点初次启动生成凭据；使用受信证书时按系统信任校验，使用自动生成的自签证书时按管理员复制的指纹验证。用户不用手配 CA 或第二个端口。节点显式启用明文后，监听器使用原生明文 HTTP/2（h2c，客户端直接发送 HTTP/2 前言，不经 HTTP/1.1 Upgrade）；接入地址为 `http://` 且不含证书指纹。Bearer 验证不变，但数据不加密，对端身份也无 TLS 校验。一个监听器只使用一种传输，不因 TLS 或连接失败退回明文。显式启用 HTTP 后，文件直连也使用明文 HTTP/1.1；客户端依据已连接节点的传输模式决定是否接受 HTTP 票据，HTTPS 节点始终拒绝 HTTP 票据。
2. 客户端先查询节点标识、协议主/次版本、Agent 版本和本次启动标识，再读取**实际就绪**的插件及其版本、代次、动作和参数描述。空宿主可连接、可查询，返回空能力表。未来方法没有实现时不注册、不宣传；客户端不能把描述符当作运行时能力表。
3. 所有普通插件共用 `PluginService/Invoke`。网络上的请求是 Protobuf；插件的动态输入/输出使用 `google.protobuf.Struct`，由动作的 schema 描述。需要保留精度的 64 位业务标识或整数在动态字段中使用约定的字符串，不通过浮点数传递。按兼容方式增加动作无需重编宿主或客户端。客户端显示实际回执中的插件版本和执行代次。
4. 证书不匹配在 TLS 阶段失败；令牌不正确为 `UNAUTHENTICATED`，消息或参数无效为 `INVALID_ARGUMENT`，插件/动作不存在为 `NOT_FOUND`，已知但不可用为 `UNAVAILABLE`。在接收消息的边界校验结构和请求归属，不能让错配的 Worker 回执完成另一调用。这样的检查防止具体实现错误，不代替面板授权；未登记命令或路径不是拒绝理由。操作系统报错保留实际原因。
5. `request_id` 标识一次调用，不是“恰好执行一次”的保证。连接可重建，只读查询可重试；`Invoke` 默认不自动重发，也不做并发重试。已派发后超时、断线且无确定回执时标为“结果未知”，不要因重连或插件换代把它派发第二次。

对外包名为 `gsm.agent.v1`。客户端与宿主使用同一份 `.proto` 生成绑定；调试工具可随包携带描述符，不要求用户启用服务端反射。v1 不复用已删字段号、不改变现有方法的流方向，删除字段时保留其编号和名称；破坏性变更另起主版本。Agent ↔ 本机插件 Worker 的版本化 IPC 独立于节点网络协议，Rutis 不暴露为第二个网络 API。

<a id="plugin-management"></a>

## 插件管理（API 1.1）

与原方法共用监听器、HTTP/2 传输和 Bearer 验证；空节点也提供管理方法。旧客户端还可用原有方法，旧节点对新方法返回 `UNIMPLEMENTED`。

| 方法 | 请求与结果 |
| --- | --- |
| `ListPlugins` | 返回节点 `boot_id`、Agent 版本、目标平台、已安装状态、离线候选及不可选原因。`ListCapabilities` 仍只返回可调用的插件能力 |
| `InstallPlugin` | 按 `plugin_id` 与列表返回的 `archive_sha256`、`package_digest` 选中一个插件。安装时重新核对摘要及兼容性，不会下载、接收路径或附带安装其余组件 |
| `SetPluginEnabled` | `enabled` 必须明确指定。禁用后不再接收请求且下次不启动；启用需通过兼容性、依赖及就绪检查 |
| `ForceStopPlugin` | 明确指定 `plugin_id`、`generation`、列表返回的 `boot_id`，不允许旧节点启动标识或旧代次误停新 Worker |
| `UninstallPlugin` | 依赖检查成功后先禁用，确认进程退出后移除载荷。停止或删除失败时，可以查到禁用状态和卸载进度 |

管理写请求均携带 `request_id`。RPC 报文无效、未认证和强停请求的 `boot_id` 已过期分别返回对应的 gRPC 错误；上述生命周期写请求处理后返回 `PluginMutationReply`，必须检查 `applied`，不能只看 gRPC `OK`。`problem` 提供失败原因代码、说明和适用时的依赖 ID、要求与实际版本。部分完成的操作也如实返回当前 `installed`，完全卸载后该项不再存在。只读列表可重试；写请求断线后不自动重发，先刷新真实状态，`request_id` 不提供去重保证。

### 手动重载（API 1.4）

`PluginManagementService/ReloadPlugin` 复用本节的 Bearer 认证及 `PluginMutationReply`。一元请求仅含 `request_id` 与 `plugin_id`，节点从本地已有位置读取配置。`PluginInventory.supports_reload` 明确本节点支持该操作，旧节点缺省为 `false`。`InstalledPlugin.custom_reload` 表示已就绪 Worker 协商了原位重载；没有钩子时，重载等旧 Worker 退出后重新启用原包。管理回执和清单不传配置路径或内容。

请求已受理后，调用方断线不会中止节点上的操作。回执丢失先查询实际状态，必要时用插件业务查询核对配置效果。原位重载不会改变代次，代次相同不能据此推断操作未执行；客户端不自动重发。旧节点对新 RPC 返回 `UNIMPLEMENTED`。

### 插件配置编辑（API 1.8）

`PluginManagementService/GetPluginConfig` 与 `SavePluginConfig` 都是同一监听器上的一元 gRPC，沿用 HTTP/2 与 Bearer 认证。旧节点对新方法返回 `UNIMPLEMENTED`；清单的 `supports_config_edit` 和已装项的 `has_editable_config` 在旧节点均缺省为 `false`，客户端应同时检查两者。该能力只针对宿主发现的既有配置，不接受路径，不为无配置的插件创建配置，也不改变原手动重载。

- 读取仅传 `plugin_id`，回执包括该 ID、不可解读的 `revision`、原样 `json_text` 和保存模式。模式区分原位重载（`IN_PLACE`）、重启 Worker（`RESTART_WORKER`）与只保存（`SAVE_ONLY`）；禁用插件不能被保存操作自动启用。可读的 UTF-8 正文即使不是有效 JSON 或为空也可回读以便修复；空正文明确传空字符串。只有能无损表示为对象时才提供 `form_available = true` 和 `fields`（键与每个值的 JSON 文本）；空对象可有表单但没有字段，否则只用原文。JSON 数值不经 `Struct` 浮点转换。
- 保存传 `request_id`、`plugin_id`、读取取得的 `expected_revision` 和完整 `json_text`。宿主先验证候选，再在对应插件的生命周期事务内核对版本并尝试保存及必要的重载。无法确认目标或版本过期时不覆盖，客户端应重新读取再处理差异。错误、日志与插件清单不包含正文或字段值；客户端不缓存、不记日志、不保留配置历史。
- 保存回执含 `request_id`、当前 `installed`（仍已装时）、可选 `revision`、`outcome` 和可选的安全诊断 `message`。`RELOADED` 表示新配置已重载，`SAVED` 表示只保存，`UNCHANGED` 表示无需修改；`RESTORED` 表示尝试失败但已恢复，`NEEDS_REVIEW` 表示需要人工核查，不能把 gRPC `OK` 当成保存或重载成功。没有可靠版本时可省略 `revision`。
- `NOT_FOUND` 表示插件未装或没有已知配置；请求参数或候选无效为 `INVALID_ARGUMENT`；版本冲突、配置不可编辑或状态不允许为 `FAILED_PRECONDITION`；事务中断且结果未知时可能返回 `ABORTED`。只读可重试；保存断线不会取消已受理事务，结果未知时先读实际配置和插件状态，不自动重发。`request_id` 不提供去重保证。

## 插件异步任务（API 1.2）

`ListCapabilities` 的 `Action.asynchronous` 声明动作是否持久入队。异步 `Invoke` 的 `task` 是已受理的任务快照，`output` 同时保留 `{taskId,state}` 以供旧工具显示；普通同步动作仍按原契约返回，不包含 `task`。排队时没有执行代次；执行代次从首次领取后的 `TaskStatus.generation` 读取。

- `TaskService/GetTask` 可按任务 ID 或 `submission_key = (plugin_id, action, request_id)` 获取持久快照。提交回执丢失时优先按原键查。相同异步键、相同输入返回原任务；不同输入为 `ALREADY_EXISTS`。普通同步 `Invoke` 不享有此幂等语义。
- `TaskService/CancelTask` 的基础行为是取消排队任务，取消与领取在宿主 SQLite 中原子互斥。已取消的任务可重复查询、取消；不支持执行中取消的动作在领取后保持 `FAILED_PRECONDITION`。请求断线不停止已受理工作；不能确认实际业务结果时返回 `OUTCOME_UNKNOWN`，不自动重跑。
- R4b 规划按动作可选的执行中取消，复用 `CancelTask`。接受取消请求并不等于已经取消；只有执行方确认停止且未发布，宿主才持久化 `CANCELLED`。提交已不可撤回时不改写已有终态。没有声明或协商该能力的插件不改变语义。
- 两个新增方法和旧 RPC 共用监听器与 Bearer 鉴权。插件进程不通过网络调用任务库；SDK 经本机任务 IPC 请求本插件的结构化操作。使用和升级说明见[统一使用文档：异步任务](../usage.md#async-tasks)。

## 实例资源（API 1.7）

- `ResourceService/Watch` 请求指定 `plugin_id` 和不带提供方前缀的 `run.instance_id`、`run.run_id`，服务端只读推送绑定同一代次的 `ResourceReading`。与管理 RPC 共用认证和 HTTP/2；不通过终端流，不建立第二个节点监听器。能力表仅由声明该流的已就绪 Worker 公布。相同参数也可经 `Invoke` 调用该插件的 `instance.resources.get` 获取快照。
- 资源样本中的可选数值缺省表示不可用或尚未取得，不等于零。CPU 使用率 `100%` 代表一个逻辑核；内存、进程或 Linux 任务数用样本的口径说明。不写入历史库，取消订阅、网络断开、管理组件换代均不停止游戏；重连指定原运行代次，不重放历史或接到同一实例的新运行。流结束后可查询实际实例状态。
- 限额在插件现有的实例配置里指定，生效和失败通过启动的原任务查询。旧节点没有该流；旧客户端和未使用限额的旧实例不改变原接口。对动态 Struct 的 64 位字节数保持十进制字符串，强类型 Protobuf 使用 `uint64`。

## 发行包维护（API 1.7）

- `PackageService/GetPolicy` 返回包大小上限与 `plugin_signing` v1：构建内置所有者指纹、实际无签名例外、宿主锁及同批独立更新执行器能力。无法确认配置或旧节点不报告能力时，不派发新写；旧布尔字段不能表示普通插件与特权更新的区别。`BeginUpload` 在管理认证后签发短期单次 PUT URL，`GetUpload` 查封存结果与节点计算的摘要。正文与业务文件共用监听但路径不同，不接收宿主写入路径，不用 `file.manager` 或 gRPC 转发归档。HTTPS 是默认；仅当节点明确使用 HTTP 时才提供明文票据。URL 不是应用包的授权，不放入日志或普通历史。
- `Prepare`、`Apply` 只受理持久任务，均可通过 `TaskService/GetTask` 按 ID 或 `(plugin_id="@package-maintenance", action="package.prepare"/"package.apply", request_id)` 查询。应用须引用成功的预览、精确归档摘要和明确的组件集合。预览增加 `signatureStatus`（`verified` 或 `absent`），已验签时 `publisherKeyId` 为实际指纹；无签名时 `unsignedPolicyGeneration` 仅用于节点在应用前复核同一次本机授权。旧收据可查询但不能作为新的写入授权；关闭后重新开启不能复活旧预览。标准客户端一次「上传并更新」自动调用这些接口；完整包先单独提交 Agent 本体，再用原归档准备插件。上传未完成、归档不符或候选不兼容均不切换对应组件。已受理后断线不撤销；客户端查原任务，不盲目重发。
- 节点管理认证不替代所有者签名。存在错误、错钥或伪造封套、缺少或无法确认构建信任、载荷发生变化，均不属于无签名例外。普通插件切换沿用生命周期事务，切换前复核归档绑定、包摘要及适用的本机授权代次。Agent 本体或 Linux 特权文件组合始终要求受信签名，由同批独立本机执行器核对安装归属、原启动标识、归档和载荷摘要、兼容性和健康检查；文件组合仍核对本机预先登记的准确整包摘要和原文件授权。执行器不直接写任务库；由 Agent 对账原任务及实际更新或自动回退。旧 API 字段号和插件 IPC 不变，本地离线安装使用同一发行校验。

## 现在定边界，以后做业务

**终端和日志的边界。** 网页终端 ↔ 调试工具本地连接层（以后是面板后端）用 WebSocket；连接层 ↔ Agent 走同一管理监听器上已鉴权的原生 gRPC。`Attach` 不隐式创建或停止会话；首帧 `open` 绑定节点内唯一的 `(instance_id, run_id)`，而不是 Worker 代次或 Agent 启动标识。`output.seq` 和 `after_seq` 对同一运行代次有效，超过有界缓存返回 `gap`；输入被接收不等于程序执行成功，resize 须对应实际后端操作。关闭标签页、断流、重载只撤订阅，可按原运行和游标再连，不重发未确认输入。浏览器不持有节点管理令牌，不增加节点端口。不论原生 PTY 还是后续 Engine TTY 都用这个约定；独立的日志服务不因实现 `Attach` 自动开启。

**文件直连。** 以下载存档为例：面板通过已认证的 `CreateTransfer` 指定方向和实际路径；节点返回 `transfer_id` 和带本次传输短期凭据的地址字段 `https_url`。默认节点返回 HTTPS 地址；管理员显式配置明文 HTTP 时返回 HTTP 地址，浏览器不得自行更改协议或跟随重定向。浏览器向该地址发 `GET`；上传同理，向上传地址发 `PUT`。URL 只授权这次指定的传输，不携带真实主机路径或节点管理令牌。Windows 文件操作由节点实际运行身份的系统权限决定；Linux 文件管理使用本机安装入口授予的单一目录树。同一权限同时作用于文件管理动作、归档与传输；获得票据不会扩大权限，换根后旧票据不得使用。状态从 `GetTransferStatus` 查询；上传成功指节点已提交目标文件，下载完成指节点已完成发送，不声称浏览器已经写盘。写操作结果不确定时先核对真实状态，不自动重放。首版不做断点续传；以后若实现，下载的 HTTP Range 不能当作分块上传协议。

**部署与扩展点。** gRPC 与文件插件的 HTTP(S) 直连默认使用同一节点监听端口，按协议和路由分派；没有就绪提供方时不提供传输能力。HTTPS 下文件票据使用 HTTPS；只有管理员显式启用明文 HTTP 时，才在同一监听器接受 HTTP/1.1 文件请求并返回 HTTP 票据。管理地址能被面板访问，不等于直传地址能被浏览器访问。HTTPS 文件直连要求浏览器信任实际证书；管理客户端的证书指纹不能替浏览器授信。跨域上传需由文件入口支持浏览器的预检。不具备直连条件时明确提示；正文始终不经中转，不悄悄改用另一协议。Agent 主动出站是另一个可选接入方式，不是 R1 的依赖，也不自动提供浏览器文件通道。

**验收归属。** 当前实施与是否实测以[唯一开发文档](../development.md)和[实测范围规则](delivery.md#verification-scope)为准。协议实测参考范围：R1 用真实 Windows/Linux Agent 和临时客户端验证三个 RPC、鉴权错误、空能力表、插件热更后的调用与断线结果；R3a 验证真实终端输入、resize、断线及 Agent/Worker 重载后接回原运行代次；R4 从真实浏览器上传和下载，比对文件内容并确认面板没有转发正文，同时测浏览器不可达时的提示。协议文件能编译不代表以上运行测试已通过。

**R1 历史契约校验（2026-12-05，不含后增的插件管理接口）。** Windows 本机与 Linux 测试机 `192.168.10.66` 使用 `protoc 36.2` 编译同一份定义（`--fatal_warnings --include_imports --descriptor_set_out`），描述符 SHA-256 均为 `da98c53ae63d50c5a8190efb9cdd6e9d940df0ba3b29e42d3abdd017ab1eec77`。核对了三个 R1 一元方法和四个后续方法的签名，确认没有用 gRPC 上传或下载文件字节的方法。测试临时文件已清理；未启动 Agent，未进行网络、终端或文件传输验收。
