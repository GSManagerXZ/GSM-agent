# R1 调试客户端局部验证

这是客户端传输与界面的开发验证记录，不代表 Agent/Worker 或发行包正式验收。

- Windows 本机：Agent 仓根执行 `cargo test --locked -p gsm-dev-client`，4 项通过，1 项手工浏览器夹具跳过。测试使用默认生成的节点身份、指纹和令牌，以及共享库的真实 HTTPS、HTTP/2、gRPC 服务；实际覆盖错指纹、`UNAUTHENTICATED`、正常回显、非法消息、保留 metadata、脱敏、空能力、`NOT_FOUND` 及相同节点换端点后的重连。新服务首次收到显式调用前 `Invoke` 计数为 0，证明未重放。
- 实际 Chromium 浏览器 → 回环客户端 → 真实 TLS 传输测试后端：由 `probe.echo` 能力生成“文本”和“延迟毫秒”表单。标准模式 `r-1e7ea0ed-eb19-4f0b-b0e4-2c97a0606b9c` 原样返回 `Windows fixture standard`；查看原始请求后旧回执和唯一历史项仍在。高级模式分别编辑 JSON、metadata 和 4250 毫秒 deadline 并显式发送，`r-windows-advanced-2` 原样返回 `Windows fixture advanced`，历史变为两项。两次实际 gRPC `OK`、版本 `1.2.3`、代次 `19`。四个未来方法在描述符下拉框禁用，三个 R1 方法可选。390×844 视口下页面无横向溢出。
- 真实 HTTP 边界：错误 Host 的 `/health` 与跨源 Origin 的 `/api/view` 均返回 403；同源请求返回恰好三个已实现方法和四个未实现方法。启动未接入节点时浏览器正常显示接入文件读取错误；发布测试接入信息后同一客户端进程自动连接。
- Windows/Linux 正常 Agent、独立 Worker 和最终发行压缩包的两种模式、热更及清理仍由整体验收验证，本记录不替代这些步骤。

## R2 多节点局部验证（Windows）

- `cargo test --locked -p gsm-dev-client`：6 通过、1 个手工传输夹具跳过；新增专用目录拒绝路径/非接入文件及持久引用测试，以及两个真实 TLS 节点的错指纹、异步发送独立计数、删除、重启与错节点替换回归。Rust Clippy 和浏览器 ES 模块语法检查均通过。
- 在独立临时目录临时构建两个正常 Agent，各装一个独立回显 Worker，两者使用自动端口。`gsm-dev-client --import-dir <独立目录> --log-dir <独立目录>` 不指定启动节点；浏览器先显示空态，再由“添加节点”选中两个私有导出副本。两者节点标识不同（`8da20176…`、`c28e53c7…`）。第一标签给 Alpha 走标准 `Invoke`，回显 `alpha-standard`；第二标签给 Beta 走高级 `Invoke`，请求 `r-beta-advanced` 回显 `beta-advanced`；从第一标签切到 Beta 不会看到第二标签的回执，切回 Alpha 正确保留标准表单和历史。
- 在第一标签向 Beta 发延迟 1800 ms 的真实回显，切到 Alpha 等回执后确认 Alpha 不显示该结果，切回 Beta 只在原节点看到 `late-beta`。移除 Alpha 后另一个标签明确提示重选；重启客户端后只有 Beta 恢复，未默认选中它，浏览器 local/session storage 均为空。使用完关闭独立 Chromium 会话、停止两个测试节点及客户端，并核对临时目录、测试 PID 和回环监听均已清理。未使用既有用户会话或用户节点状态。
- 上述为源码开发构建的局部验收，不代表最终 Windows/Linux 安装包验收；两平台发行产物由整体验收人员另行核对。
