# 插件异步任务（Agent 0.3.0 / API 1.2）

## 插件作者

可能长时间等待的操作，例如归档解压、批量处理、命令等待，不在同步 `Invoke` 的处理器中执行。用 `gsm_plugin_sdk::serve_with_tasks(plugin_id, version, actions, async_actions, handler, hooks)` 注册。其中 `actions` 包含完整的动作定义；`async_actions` 是其中异步动作名称的子集。旧 `serve` / `serve_with_hooks` 的同步行为不变。

```rust
let async_actions = vec!["archive.extract".into()];
// actions 中要有 archive.extract 的输入和业务结果描述。
serve_with_tasks(plugin_id, version, actions, async_actions, handler, hooks).await?;
```

处理器签名为 `Fn(Call, TaskContext) -> Future<Output = Result<Object, CallError>>`。宿主派发的异步调用在 `TaskContext.task_id` 中带有任务 ID；业务成功时返回实际结果，失败时返回错误。其他插件动作可用 `context.tasks.submit(action, request_id, input).await` 提交本插件异步动作，也可用 `get(task_id)` 和 `cancel(task_id)` 获取或取消本插件的排队任务。不要在同步动作里提交后又等待长任务完成，也不要占住插件唯一的任务执行槽等待同插件排队的子任务。

示例见 [回显插件](../../plugins/demo-echo/src/main.rs)。要求任务协议的插件清单应声明 `agentVersionRequirement` 至少为 `>=0.3.0`；更早的宿主无法运行新入口。SDK 不给插件数据库路径、连接、SQL 或直接写任务状态的能力。任务和业务数据仅存必要信息；不要把访问令牌、密码、私钥或大文件内容作为任务负载。

## 客户端调用

1. `NodeService/ListCapabilities` 的动作字段 `asynchronous` 为 `true` 时，照常向 `PluginService/Invoke` 发请求。收到 `InvokeReply.task.taskId` 表示已持久受理，不代表业务成功。兼容输出 `output.taskId` 也可用。
2. 同一节点调用 `gsm.agent.v1.TaskService/GetTask`，请求 `{"taskId":"…"}`。若提交响应丢失，用 `{"submissionKey":{"pluginId":"demo.echo","action":"echo.delayed","requestId":"demo-01"}}` 查询已持久的回执。异步请求键相同且输入相等时返回原任务；同键异输入返回 `ALREADY_EXISTS`。不要把这一约定用于普通同步动作。
3. `CancelTask` 请求 `{"taskId":"…"}`，只取消排队任务；取消成功后用同 ID 再查仍为已取消。任务已领取时拒绝取消，不杀 Worker 或任何进程。关闭连接不等于取消。

在调试客户端启用 `demo.echo` 后，可在标准模式选择 `echo.delayed`，填写 `text` 和 `delayMs`。高级模式同样能发送以下 `Invoke` 请求，再选择 `TaskService/GetTask` 查询；`echo.submit` 则演示插件经 SDK 受理同一延时动作。

```json
{"requestId":"demo-01","pluginId":"demo.echo","action":"echo.delayed","input":{"text":"hello","delayMs":3000}}
```

| 状态 | 含义 |
| --- | --- |
| `QUEUED` | 已持久入队，等待匹配的包和执行槽；此时可取消 |
| `RUNNING` | 已领取，即将或已经派发；未证明业务执行完成 |
| `SUCCEEDED` / `FAILED` | 已持久保存业务回执或明确错误 |
| `OUTCOME_UNKNOWN` | 节点或 Worker 在确定回执前中断，或确定结果无法保存；核对业务实际状态，不自动重放 |
| `CANCELLED` | 排队时已取消，不会派发 |

## 节点维护

- 各节点的 SQLite 库位于其私有状态目录下。宿主持有节点租约，用一个专用线程和一个 SQLite 连接顺序处理事务；业务执行与数据库连接分离。当前未完成任务最多 1,024 个，单份输入、输出最多 256 KiB；同插件同时至多一个任务、不同插件全节点至多八个。同步短调用不占任务槽。
- 更新时，排队任务继续等待受理时相同的包摘要；可在停止期间保留，恢复匹配包后执行，或直接取消排队任务。重启发现遗留运行记录时标为结果未知。两者均不把任务盲目交给新版 Worker。
- 当前不自动删除历史与幂等记录。请监控状态盘空间；备份任务库前停止该 Agent，不能并发修改数据库或单独删除记录。降级前先处理或记录未完任务，停节点，保留数据库备份；旧宿主不能驱动异步任务，也不能启用要求新框架的插件。恢复时不要删库来触发重跑。
