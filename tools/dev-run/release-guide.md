# GSManager Agent 离线包

请把未解压的本平台压缩包和同次发布的安装入口放在同一个目录。Windows 双击 `gsm-setup.exe`；Linux 在终端运行 `bash gsm-setup.sh`。用户不需要 Rust、源码或网络下载。请从可信来源取得入口和压缩包，载荷摘要只能核对内容，不证明发布者身份。

安装入口根据包内 `release-manifest.json` 判断平台和可选组件，不依赖包名。首次确认安装前可取消不需要的插件；再次运行同一入口可选择要更新的 Agent 或插件，未选择的组件不因更新被移除。Windows 版使用当前账户后台进程，不需要为 Agent 和每个 Worker 保持控制台窗口。Linux 使用 systemd。保留入口，以便无包时仍能管理节点。

调试客户端使用本机回环网页，通过原生 TLS/gRPC 连接选中的节点。不同节点的接入信息应通过受保护的渠道传递，不要把令牌放入 URL、聊天或公开日志。Agent 包中的 `docs/agent-descriptor.bin` 是 Protobuf 描述符；无须为浏览器开放客户端的本机端口。
