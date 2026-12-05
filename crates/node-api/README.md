# GSM 节点共享传输

宿主先建立仅运行账户和必要的系统管理账户可访问的 state 目录，再用 `Identity::load_or_create` 取得节点身份。绑定 `TcpListener` 后，通过 `Identity::publish_access` 写入客户端可达、且与监听传输方式一致的地址（端口设为 0 时，使用实际监听端口；通配绑定地址不是对外地址），最后把监听器、身份、`Backend` 和退出信号交给 `serve`。`node-identity.json` 持久化节点 ID、随机令牌及自签证书与私钥；`connection-info.json` 含令牌，不能放进日志、普通页面、仓库或安装包。目录权限由宿主负责；Unix 状态文件权限为 `0600`，Windows 新文件继承私有目录的 DACL。

默认发布 SHA-256 叶证书 DER 指纹（64 位十六进制），客户端验证指纹及 TLS 握手签名。该模式用复制接入信息时建立的指纹信任替代域名、CA 和有效期校验，适用于使用动态地址的自签节点。受信证书可通过 `ConfiguredTls` 提供 PEM 证书链（叶证书在首位）和 PEM 私钥；`publish_fingerprint: false` 时，客户端使用平台信任及主机名校验。不存在校验失败后放宽信任或退回明文的路径。

显式配置明文的宿主用 `Identity::load_or_create_plaintext`，公布 `http://` 地址并省略指纹；首次明文启动不生成证书。关闭明文后恢复已有 TLS 证书，或首次生成自签证书，节点 ID 和令牌不变。`Connection::connect` 只在 `endpoint` 明确为 `http://` 且无证书指纹时使用明文 HTTP/2；RPC 始终需要 Bearer 认证。

客户端从显式文件 `AccessInfo::read`、状态目录 `AccessInfo::from_state`，或由调用者解析同一 JSON。用 `Connection::connect` 建立共享通道，调用前用 `Connection::authorize` 写入敏感的 `authorization` metadata。连接错误不含原始接入信息；令牌不匹配由 RPC 返回 `UNAUTHENTICATED`。发布的信息不包含私钥；不要把整个 `AccessInfo` 序列化进缓存或普通日志。客户端断线时不要自动重发已发出的 `Invoke`。

`DESCRIPTOR_SET` 和 `proto` 由同一份定义及 vendored `protoc` 生成。描述符完整包含未来契约，UI 可用 `R1_METHODS` 选择本轮三个方法；实际插件能力应查询 `ListCapabilities`。TLS 监听器的路由组装独立于业务实现，未来可在同一监听器合并 HTTPS 文件路由；R1 只注册节点和插件服务，不启动文件路由、反射或额外端口。
